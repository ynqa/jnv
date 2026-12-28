use std::{collections::BTreeSet, sync::Arc};

use promkit_widgets::{
    core::{crossterm::event::Event, grapheme::StyledGraphemes, Widget},
    listbox::{self, Listbox},
    serde_json,
};
use tokio::{
    sync::{mpsc, Mutex, RwLock},
    task::{self, JoinHandle},
};

use crate::{
    config::CompletionKeybinds,
    context::{Index, SharedContext},
    guide::{GuideAction, GuideMessage},
    json,
    query_editor::QueryEditorAction,
};

/// Progress information for loading suggestions
#[derive(Clone, Default)]
pub struct SuggestionLoadProgress {
    pub is_complete: bool,
    pub loaded_path_count: usize,
}

/// Store for suggestions with thread-safe access
struct SuggestionStore {
    /// Unique paths in depth order, then lexicographically within each level.
    paths: BTreeSet<(usize, String)>,
    progress: SuggestionLoadProgress,
}

#[derive(Clone)]
pub struct SharedSuggestionStore(Arc<Mutex<SuggestionStore>>);

impl SharedSuggestionStore {
    /// Collect suggestions that start with the given prefix
    pub async fn collect_matches(&self, prefix: &str) -> (Vec<String>, SuggestionLoadProgress) {
        let store = self.0.lock().await;
        let items = store
            .paths
            .iter()
            .map(|(_, path)| path)
            .filter(|p| p.starts_with(prefix))
            .cloned()
            .collect::<Vec<_>>();
        (items, store.progress.clone())
    }
}

/// Count object keys and array indices in a path emitted by jsonz.
/// The identity "." and the leading dot in ".[0]" are not keys.
fn path_depth(path: &str) -> usize {
    let mut depth = 0;
    let mut bytes = path.bytes().peekable();
    while let Some(byte) = bytes.next() {
        match byte {
            b'.' if matches!(bytes.peek(), None | Some(b'[')) => {}
            b'.' if bytes.next_if_eq(&b'"').is_some() => {
                depth += 1;
                // A quoted key can contain dots and brackets.
                while let Some(ch) = bytes.next() {
                    if ch == b'\\' {
                        bytes.next();
                    } else if ch == b'"' {
                        break;
                    }
                }
            }
            b'.' | b'[' => depth += 1,
            _ => {}
        }
    }
    depth
}

/// Spawn a background loader and return shared suggestion store with task handle.
pub fn spawn_initialize(
    input: &'static str,
    max_streams: Option<usize>,
    chunk_size: usize,
) -> (SharedSuggestionStore, JoinHandle<()>) {
    let shared = SharedSuggestionStore(Arc::new(Mutex::new(SuggestionStore {
        paths: BTreeSet::new(),
        progress: SuggestionLoadProgress::default(),
    })));

    let shared_for_loading = shared.clone();
    let loader_task = task::spawn(async move {
        // Load paths in a streaming manner and update the shared store incrementally
        let iter = match json::get_all_paths(input, max_streams).await {
            Ok(iter) => iter,
            Err(_) => {
                let mut store = shared_for_loading.0.lock().await;
                store.progress.is_complete = true;
                return;
            }
        };

        // Process paths in chunks to avoid holding the lock for too long
        let mut batch = Vec::with_capacity(chunk_size);
        for path in iter {
            batch.push((path_depth(&path), path));

            if batch.len() >= chunk_size {
                let loaded = batch.len();
                let mut store = shared_for_loading.0.lock().await;
                for item in batch.drain(..) {
                    store.paths.insert(item);
                }
                store.progress.loaded_path_count += loaded;
            }
        }

        // Insert any remaining paths after the loop
        let remaining = batch.len();
        let mut store = shared_for_loading.0.lock().await;
        for item in batch {
            store.paths.insert(item);
        }

        // Mark loading as complete and update progress
        store.progress.loaded_path_count += remaining;
        store.progress.is_complete = true;
    });

    (shared, loader_task)
}

/// Navigator for managing the state of suggestions
/// and interactions in the completion view.
pub struct CompletionNavigator {
    shared_suggestions: SharedSuggestionStore,
    state: listbox::State,
    /// Number of suggestions to load in each chunk
    /// when the user scrolls near the end of the list.
    search_result_chunk_size: usize,
    /// Buffered suggestions that are not yet visible in the listbox.
    remaining_items: Vec<String>,
    /// Raw input document, for evaluating the base expression of a piped query.
    input: &'static str,
    /// Max JSON streams to consider when evaluating the base expression.
    max_streams: Option<usize>,
    /// Lazily-parsed input stream, cached so a piped completion does not
    /// re-deserialize the whole document on every keypress.
    cached_stream: Option<Vec<serde_json::Value>>,
    /// Query text up to the start of the segment being completed; prepended to
    /// each suggestion so the editor keeps the `.foo | ` context intact.
    preserved_prefix: String,
    /// Query text right of the cursor, preserved verbatim and appended after
    /// each suggestion so mid-line completion keeps the trailing text intact.
    preserved_suffix: String,
}

impl CompletionNavigator {
    pub fn new(
        shared_suggestions: SharedSuggestionStore,
        state: listbox::State,
        search_result_chunk_size: usize,
        input: &'static str,
        max_streams: Option<usize>,
    ) -> Self {
        Self {
            shared_suggestions,
            state,
            search_result_chunk_size,
            remaining_items: Default::default(),
            input,
            max_streams,
            cached_stream: None,
            preserved_prefix: String::new(),
            preserved_suffix: String::new(),
        }
    }

    /// Get the currently selected item in listbox, spliced into the preserved
    /// query context: `prefix + suggestion + suffix`. Returns the full editor
    /// text and the cursor position (a `char` index) just after the inserted
    /// suggestion, so mid-line completion lands the cursor before the suffix.
    fn get_current_item(&self) -> (String, usize) {
        let head = format!("{}{}", self.preserved_prefix, self.state.listbox.get());
        let cursor = head.chars().count();
        (format!("{head}{}", self.preserved_suffix), cursor)
    }

    /// Parsed input stream, deserialized once on first use and cached. Returns
    /// an empty slice if the input fails to parse (the caller then offers no
    /// suggestions rather than crashing).
    fn input_stream(&mut self) -> &[serde_json::Value] {
        if self.cached_stream.is_none() {
            self.cached_stream =
                Some(json::deserialize(self.input, self.max_streams).unwrap_or_default());
        }
        self.cached_stream.as_deref().unwrap_or_default()
    }

    /// Create graphemes for rendering the completion navigator.
    pub fn create_graphemes(&self, width: u16, height: u16) -> StyledGraphemes {
        self.state.create_graphemes(width, height)
    }

    /// Returns true when the cursor is close enough to the visible tail
    /// and preloading the next chunk is beneficial.
    fn is_near_visible_tail(&self) -> bool {
        self.state
            .listbox
            .len()
            .saturating_sub(self.state.listbox.position())
            < self.state.config.lines.unwrap_or(1)
    }

    fn move_down(&mut self) {
        // First, move the cursor down by one item.
        self.state.listbox.forward();

        // Then, check if we need to load more items
        // when the cursor is close to the end.
        if self.is_near_visible_tail() {
            self.append_next_chunk_if_needed();
        }
    }

    fn append_next_chunk_if_needed(&mut self) {
        if self.remaining_items.is_empty() {
            return;
        }
        let items = self.remaining_items.drain(
            ..self
                .search_result_chunk_size
                .min(self.remaining_items.len()),
        );
        for item in items {
            self.state.listbox.push_string(item);
        }
    }

    /// Handle a user input event to update the completion navigator's state accordingly.
    /// Returns `Some((text, cursor))` if the event triggers a selection change that should
    /// update the query editor, where `cursor` is a `char` index into `text`.
    fn handle_user_event(
        &mut self,
        event: &Event,
        completion_keybinds: &CompletionKeybinds,
    ) -> Option<(String, usize)> {
        if self.state.listbox.is_empty() {
            return None;
        }

        // Move up.
        if completion_keybinds.up.contains(event) {
            self.state.listbox.backward();
            return Some(self.get_current_item());
        }

        // Move down (and load more if near the end).
        if completion_keybinds.down.contains(event) {
            self.move_down();
            return Some(self.get_current_item());
        }

        None
    }

    async fn enter(
        &mut self,
        query: &str,
        cursor: usize,
    ) -> (Option<(String, usize)>, SuggestionLoadProgress) {
        let seg = crate::completion_ctx::segment_at_cursor(query, cursor);
        self.preserved_prefix = seg.preserved_prefix;
        self.preserved_suffix = seg.suffix;
        let segment = &seg.segment;

        let (items, progress) = if seg.base.is_empty() {
            // Root context: use the precomputed, incrementally-loaded path store.
            self.shared_suggestions.collect_matches(segment).await
        } else {
            // Piped/context: evaluate the base expression and enumerate paths of
            // its output, so suggestions are relative to the piped value.
            let stream = self.input_stream();
            let items = match json::relative_paths(&seg.base, stream) {
                Ok(mut paths) => {
                    paths.retain(|p| p.starts_with(segment));
                    paths.sort();
                    paths.dedup();
                    paths
                }
                // Base is invalid or still being typed: offer nothing, don't crash.
                Err(_) => Vec::new(),
            };
            let progress = SuggestionLoadProgress {
                is_complete: true,
                loaded_path_count: items.len(),
            };
            (items, progress)
        };
        let head_item = self.initialize_session_items(items);
        (head_item, progress)
    }

    /// Initialize a completion session with a new search result set.
    /// This method always resets previous session state first.
    fn initialize_session_items(&mut self, mut items: Vec<String>) -> Option<(String, usize)> {
        self.clear_session_state();

        if items.is_empty() {
            return None;
        }

        let used = items
            .drain(..self.search_result_chunk_size.min(items.len()))
            .collect::<Vec<_>>();
        self.remaining_items = items;
        self.state.listbox = Listbox::from(used);
        Some(self.get_current_item())
    }

    /// Reset completion session state.
    /// This clears both visible list items and buffered remaining items.
    fn clear_session_state(&mut self) {
        self.state.listbox = Listbox::from(Vec::<String>::new());
        self.remaining_items.clear();
    }
}

pub enum CompletionAction {
    /// Triggered when the user enters the completion view with the current
    /// query and the cursor as a byte offset into it.
    Enter { query: String, cursor: usize },
    /// Triggered when the user leaves the completion view.
    Leave,
    /// Triggered on user input events within the completion view, such as navigation keys.
    UserEvent(Event),
}

/// Spawn a background task to manage the completion navigator's state and interactions.
pub fn start_completion_task(
    mut action_rx: mpsc::Receiver<CompletionAction>,
    shared_ctx: SharedContext,
    shared_completion: Arc<RwLock<CompletionNavigator>>,
    shared_renderer: promkit_widgets::core::render::SharedRenderer<Index>,
    query_editor_action_tx: mpsc::Sender<QueryEditorAction>,
    guide_action_tx: mpsc::Sender<GuideAction>,
    completion_keybinds: CompletionKeybinds,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(action) = action_rx.recv() => {
                    let area = shared_ctx.area().await;
                    let completion_view = {
                        let mut completion = shared_completion.write().await;
                        match action {
                            CompletionAction::Enter { query, cursor } => {
                                let (head_item, load_progress) = completion.enter(&query, cursor).await;
                                match head_item {
                                    Some((text, cursor)) => {
                                        let message = if load_progress.is_complete {
                                            GuideMessage::LoadedAllSuggestions(load_progress.loaded_path_count)
                                        } else {
                                            GuideMessage::LoadedPartiallySuggestions(load_progress.loaded_path_count)
                                        };
                                        guide_action_tx.send(GuideAction::Show(message)).await?;
                                        query_editor_action_tx
                                            .send(QueryEditorAction::ReplaceText { text, cursor })
                                            .await?;
                                    }
                                    None => {
                                        guide_action_tx
                                            .send(GuideAction::Show(GuideMessage::NoSuggestionFound(query)))
                                            .await?;
                                        shared_ctx.set_active_index(Index::QueryEditor).await;
                                        completion.clear_session_state();
                                    }
                                }
                            }
                            CompletionAction::UserEvent(event) => {
                                if let Some((text, cursor)) = completion.handle_user_event(&event, &completion_keybinds) {
                                    query_editor_action_tx
                                        .send(QueryEditorAction::ReplaceText { text, cursor })
                                        .await?;
                                } else {
                                    shared_ctx.set_active_index(Index::QueryEditor).await;
                                    completion.clear_session_state();
                                    query_editor_action_tx
                                        .send(QueryEditorAction::UserEvent(event))
                                        .await?;
                                }
                            }
                            CompletionAction::Leave => {
                                completion.clear_session_state();
                            }
                        }
                        completion.create_graphemes(area.0, area.1)
                    };

                    shared_renderer
                        .update([(Index::Completion, completion_view)])
                        .render()
                        .await?;
                }
                else => break,
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_path_separators() {
        assert_eq!(path_depth("."), 0);
        assert_eq!(path_depth(".[0][1]"), 2);
        assert_eq!(path_depth(r#".a"b.c.d"#), 3);
        assert_eq!(path_depth(r#"."a\"b.c".d"#), 2);
    }

    #[tokio::test]
    async fn suggests_siblings_before_descendants_across_batches() {
        let input = r#"{"a":{"deep":1},"b":2} {"a":{"deep":3},"aa":4}"#;
        let (store, loader) = spawn_initialize(input, None, 2);
        loader.await.unwrap();

        let (items, progress) = store.collect_matches(".").await;
        assert_eq!(items, [".", ".a", ".aa", ".b", ".a.deep"]);
        assert!(progress.is_complete);
        assert_eq!(progress.loaded_path_count, 8);
        let (items, _) = store.collect_matches(".a").await;
        assert_eq!(items, [".a", ".aa", ".a.deep"]);
    }

    #[tokio::test]
    async fn ranks_array_indices_and_quoted_keys_by_level() {
        let input = r#"[{"a.b":{"c":1},"z":2},[3],4]"#;
        let (store, loader) = spawn_initialize(input, None, 100);
        loader.await.unwrap();

        let (items, _) = store.collect_matches(".[").await;
        assert_eq!(
            items,
            [
                ".[0]",
                ".[1]",
                ".[2]",
                r#".[0]."a.b""#,
                ".[0].z",
                ".[1][0]",
                r#".[0]."a.b".c"#,
            ]
        );
    }
}
