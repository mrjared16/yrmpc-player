//! SearchPaneV2 - New search pane using ContentView + InteractiveListView
//!
//! This implementation uses ContentView<SearchableContent> for hierarchical
//! navigation and reuses InputGroups from the legacy search pane for search
//! inputs.
//!
//! ## Architecture (per ADR-unified-view-architecture)
//!
//! - ContentView<SearchableContent> for content stacking
//! - InputGroups wrapped in SearchInputZone for input handling
//! - Phase management for input vs browse focus
//!
//! ## Traits Implemented
//!
//! - Legacy `Pane` trait (for current UI system)
//! - New `NavigatorPane` + `TabPane` traits (for Navigator system)

use anyhow::Result;
use crossterm::event::KeyCode;
use itertools::Itertools;
use std::{
    sync::{Arc, Mutex, OnceLock, atomic::{AtomicU64, Ordering}},
    time::Instant,
    time::Duration,
};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::Span,
    widgets::{Block, Borders, List, ListItem, ListState},
};

use super::{Pane, browser::SongExt};
use crate::{
    QueryResult,
    backends::{
        BackendActions,
        messaging::{ScopedSearch, ScopedSearchCompletion, ScopedSearchRole},
        youtube::protocol::play_intent::{ContextSource, PlayIntent},
    },
    config::{keys::CommonAction, tabs::PaneType},
    ctx::Ctx,
    domain::{ContentType, DetailItem, SearchResultsContent, SearchableContent, Song},
    mpd::mpd_client::Filter,
    shared::{key_event::KeyEvent, macros::status_info, mouse_event::MouseEvent},
    shared::id::{self, Id},
    ui::{
        Enqueue, UiEvent,
        panes::{
            navigator_types::{
                BackspaceResult, DetailId, EntityRef, EscResult, InputMode, NavigatorPane,
                PaneAction, PaneId, TabId, TabPane,
            },
            search::inputs::{ActionResult, InputGroups, InputType, TextboxInput},
        },
        widgets::{
            content_view::ContentView,
            edit_command::{EditCommand, apply_edit_command, resolve_edit_command},
            selectable_list::NavConfig,
        },
    },
};

const SEARCH_ID: &str = "search_v2";
const SUGGESTIONS_ID: &str = "search_suggestions_v2";
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);

fn monotonic_millis() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

#[derive(Debug, Default)]
struct AutocompleteDebounce {
    generation: u64,
    pending: Option<(u64, String, u64)>,
    dispatched_generation: Option<u64>,
}

impl AutocompleteDebounce {
    fn edit(&mut self, query: String, now_ms: u64) -> (u64, bool) {
        self.generation = self.generation.wrapping_add(1);
        self.dispatched_generation = None;
        let should_schedule = query.chars().count() > 1;
        self.pending = should_schedule
            .then(|| (self.generation, query, now_ms + SEARCH_DEBOUNCE.as_millis() as u64));
        (self.generation, should_schedule)
    }

    fn invalidate(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.pending = None;
        self.dispatched_generation = None;
        self.generation
    }

    fn take_due(&mut self, generation: u64, now_ms: u64) -> Option<String> {
        let (pending_generation, deadline) = {
            let (pending_generation, _, deadline) = self.pending.as_ref()?;
            (*pending_generation, *deadline)
        };
        if pending_generation != generation
            || generation != self.generation
            || now_ms < deadline
            || self.dispatched_generation == Some(generation)
        {
            return None;
        }
        self.dispatched_generation = Some(generation);
        self.pending.take().map(|(_, query, _)| query)
    }
}

fn scoped_completion_is_current(
    owner: Id,
    generation: u64,
    completion_epoch: u64,
    current_owner: Id,
    current_generation: u64,
) -> bool {
    owner == current_owner && generation == current_generation && completion_epoch == generation
}

/// Convert ContentType to string for logging
fn kind_to_string(kind: ContentType) -> &'static str {
    match kind {
        ContentType::Artist => "artist",
        ContentType::Album => "album",
        ContentType::Playlist => "playlist",
        ContentType::Track => "track",
        ContentType::Directory => "directory",
        ContentType::Video => "video",
        ContentType::Header => "header",
    }
}

/// Phase states for the search pane
#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// Entering search query (input column focused)
    Search,
    /// Browsing results (results column focused)
    BrowseResults,
}

#[derive(Debug, Clone, Copy)]
struct SearchLayout {
    input: Option<Rect>,
    results: Option<Rect>,
    preview: Option<Rect>,
}

impl SearchLayout {
    const MIN_COLUMN_WIDTH: u16 = 25;
    const NARROW_THRESHOLD: u16 = 100;

    fn compute(area: Rect, phase: Phase, has_results: bool, widths: &[u16; 3]) -> Self {
        match (phase, has_results) {
            (Phase::Search, false) => Self::full_width_input(area),
            _ if area.width < Self::NARROW_THRESHOLD => Self::two_column(area),
            _ => Self::three_column(area, widths),
        }
    }

    fn full_width_input(area: Rect) -> Self {
        Self { input: Some(area), results: None, preview: None }
    }

    fn two_column(area: Rect) -> Self {
        let [input, results] =
            Layout::horizontal([Constraint::Min(Self::MIN_COLUMN_WIDTH), Constraint::Fill(1)])
                .areas(area);
        Self { input: Some(input), results: Some(results), preview: None }
    }

    fn three_column(area: Rect, widths: &[u16; 3]) -> Self {
        let [input, results, preview] = Layout::horizontal([
            Constraint::Percentage(widths[0]),
            Constraint::Percentage(widths[1]),
            Constraint::Percentage(widths[2]),
        ])
        .areas(area);
        Self { input: Some(input), results: Some(results), preview: Some(preview) }
    }
}

#[derive(Debug, Default)]
struct AutocompleteDropdown {
    suggestions: Vec<String>,
    showing: bool,
    state: ListState,
    last_query: String,
}

impl AutocompleteDropdown {
    const MAX_VISIBLE: u16 = 8;

    fn update(&mut self, query: String, suggestions: Vec<String>) {
        if query == self.last_query && !query.is_empty() {
            self.suggestions = suggestions;
            self.showing = !self.suggestions.is_empty();
            self.state.select(None);
        }
    }

    fn set_query(&mut self, query: String) {
        self.last_query = query;
    }

    fn hide(&mut self) {
        self.showing = false;
        self.state.select(None);
    }

    fn clear(&mut self) {
        self.suggestions.clear();
        self.showing = false;
        self.state.select(None);
    }

    fn select_next(&mut self) {
        if self.suggestions.is_empty() {
            return;
        }
        let next = match self.state.selected() {
            Some(i) => (i + 1).min(self.suggestions.len() - 1),
            None => 0,
        };
        self.state.select(Some(next));
    }

    fn select_prev(&mut self) {
        if self.suggestions.is_empty() {
            return;
        }
        match self.state.selected() {
            Some(0) | None => self.state.select(None),
            Some(i) => self.state.select(Some(i - 1)),
        }
    }

    fn selected_suggestion(&self) -> Option<&str> {
        self.state.selected().and_then(|i| self.suggestions.get(i).map(|s| s.as_str()))
    }

    fn compute_overlay_rect(&self, anchor: Rect) -> Rect {
        let height = (self.suggestions.len() as u16 + 2).min(Self::MAX_VISIBLE);
        Rect { x: anchor.x, y: anchor.y + 1, width: anchor.width, height }
    }

    fn render(&mut self, frame: &mut Frame, anchor: Rect, ctx: &Ctx) {
        if !self.showing || self.suggestions.is_empty() {
            return;
        }

        let overlay = self.compute_overlay_rect(anchor);

        frame.render_widget(ratatui::widgets::Clear, overlay);

        let block = Block::default()
            .borders(Borders::LEFT | Borders::RIGHT | Borders::BOTTOM)
            .border_style(ctx.config.theme.borders_style);

        let items: Vec<ListItem> =
            self.suggestions.iter().map(|s| ListItem::new(Span::raw(format!(" {} ", s)))).collect();

        let list =
            List::new(items).block(block).highlight_style(ctx.config.theme.current_item_style);

        frame.render_stateful_widget(list, overlay, &mut self.state);
    }
}

/// SearchPaneV2 using ContentView architecture
#[derive(Debug)]
pub struct SearchPaneV2 {
    inputs: InputGroups,
    phase: Phase,
    view: ContentView<SearchableContent>,
    nav_config: NavConfig,
    autocomplete: AutocompleteDropdown,
    request_owner: Id,
    debounce_job_id: Id,
    request_epoch: Arc<AtomicU64>,
    debounce: Arc<Mutex<AutocompleteDebounce>>,
}

impl SearchPaneV2 {
    pub fn new(ctx: &Ctx) -> Self {
        let config = &ctx.config;

        // Reuse InputGroups builder from legacy search pane
        let inputs = InputGroups::builder()
            .search_config(&config.search)
            .initial_fold_case(!config.search.case_sensitive)
            .initial_strip_diacritics(config.search.ignore_diacritics)
            .search_button(config.search.search_button)
            .text_style(config.as_text_style())
            .separator_style(config.theme.borders_style)
            .current_item_style(config.theme.current_item_style)
            .highlight_item_style(config.theme.highlighted_item_style)
            .stickers_supported(ctx.stickers_supported.into())
            .strip_diacritics_supported(false) // Simplified
            .build();

        let mut view = ContentView::new();
        // Initialize with empty search results
        view.push(SearchableContent::results("Results", Vec::new()));

        Self {
            inputs,
            phase: Phase::Search,
            view,
            nav_config: NavConfig { scrolloff: config.scrolloff, wrap: config.wrap_navigation },
            autocomplete: AutocompleteDropdown::default(),
            request_owner: id::new(),
            debounce_job_id: id::new(),
            request_epoch: Arc::new(AtomicU64::new(0)),
            debounce: Arc::new(Mutex::new(AutocompleteDebounce::default())),
        }
    }

    // ========== SEARCH QUERY ==========

    /// Trigger search query using sectioned API (ADR-section-as-container)
    fn next_request_generation(&mut self) -> u64 {
        let generation = self.debounce.lock().expect("debounce state poisoned").invalidate();
        self.request_epoch.store(generation, Ordering::Release);
        generation
    }

    pub(crate) fn invalidate_requests(&mut self) {
        self.next_request_generation();
        self.autocomplete.clear();
    }

    fn edit_query(&mut self, query: String) -> (u64, bool) {
        self.edit_query_at(query, monotonic_millis())
    }

    fn edit_query_at(&mut self, query: String, now_ms: u64) -> (u64, bool) {
        let (generation, should_schedule) = self
            .debounce
            .lock()
            .expect("debounce state poisoned")
            .edit(query, now_ms);
        self.request_epoch.store(generation, Ordering::Release);
        (generation, should_schedule)
    }

    fn schedule_suggestions(&self, ctx: &Ctx, query: String, generation: u64) {
        let job = self.suggestion_job(query, generation, ctx.client_request_sender.clone());
        ctx.scheduler.schedule_replace(self.debounce_job_id, SEARCH_DEBOUNCE, move |(_, _)| {
            job(monotonic_millis())
        });
    }

    fn suggestion_job(
        &self,
        query: String,
        generation: u64,
        send: crossbeam::channel::Sender<crate::backends::messaging::ClientRequest>,
    ) -> impl FnOnce(u64) -> Result<()> + Send + 'static {
        let owner = self.request_owner;
        let epoch = Arc::clone(&self.request_epoch);
        let debounce = Arc::clone(&self.debounce);
        move |now_ms| {
            if epoch.load(Ordering::Acquire) != generation
                || debounce.lock().expect("debounce state poisoned")
                    .take_due(generation, now_ms).as_deref() != Some(query.as_str())
            { return Ok(()); }
            let callback_query = query.clone();
            send.send(crate::backends::messaging::ClientRequest::ScopedSearch(ScopedSearch {
                owner, generation, epoch, role: ScopedSearchRole::Suggestion,
                callback: Box::new(move |client| Ok(crate::QueryResult::SearchSuggestions(
                    client.get_search_suggestions(callback_query)?,
                ))),
            })).map_err(|_| anyhow::anyhow!("client request channel is closed"))?;
            Ok(())
        }
    }

    /// Trigger search query using sectioned API (ADR-section-as-container)
    fn search(&mut self, ctx: &Ctx) {
        // Get search text from primary input
        let search_text = self.inputs.inputs.iter().find_map(|input| match input {
            InputType::Textbox(TextboxInput { value, filter_key: Some(_), .. })
                if !value.is_empty() =>
            {
                Some(value.clone())
            }
            _ => None,
        });

        self.invalidate_requests();
        let Some(query_text) = search_text else {
            return;
        };
        let generation = self.next_generation_value();
        let request = ScopedSearch {
            owner: self.request_owner,
            generation,
            epoch: Arc::clone(&self.request_epoch),
            role: ScopedSearchRole::Explicit,
            callback: Box::new(move |client| {
                use crate::backends::api::{Discovery, SearchQuery};
                let results = Discovery::search(client, SearchQuery::new(&query_text))?;
                Ok(QueryResult::SearchResultSectioned(crate::domain::search::SearchResults::from(
                    results,
                )))
            }),
        };
        if let Err(err) = ctx
            .client_request_sender
            .send(crate::backends::messaging::ClientRequest::ScopedSearch(request))
        {
            log::error!(error:? = err; "Failed to queue explicit search");
        }
    }

    fn next_generation_value(&self) -> u64 {
        self.request_epoch.load(Ordering::Acquire)
    }

    fn unwrap_scoped_completion(
        &self,
        id: &'static str,
        data: QueryResult,
    ) -> Option<QueryResult> {
        if id != SEARCH_ID && id != SUGGESTIONS_ID {
            return Some(data);
        }
        let QueryResult::Any(value) = data else {
            return Some(data);
        };
        let completion = match value.downcast::<ScopedSearchCompletion>() {
            Ok(completion) => *completion,
            Err(value) => return Some(QueryResult::Any(value)),
        };
        let role_matches = matches!(
            (id, completion.role),
            (SEARCH_ID, ScopedSearchRole::Explicit)
                | (SUGGESTIONS_ID, ScopedSearchRole::Suggestion)
        );
        if !scoped_completion_is_current(
            completion.owner,
            completion.generation,
            completion.epoch.load(Ordering::Acquire),
            self.request_owner,
            self.next_generation_value(),
        )
            || !role_matches
        {
            return None;
        }
        Some(completion.result)
    }

    fn apply_autocomplete_suggestions(&mut self, suggestions: Vec<String>) {
        let current_query = self.get_current_query_string();

        if current_query == self.autocomplete.last_query && !current_query.is_empty() {
            self.autocomplete.update(current_query, suggestions);
        }
    }

    // ========== ENQUEUE ==========

    /// Get items for enqueue operations
    fn get_enqueue_items(&self, all: bool) -> Vec<Enqueue> {
        let Some(level) = self.view.current() else {
            return Vec::new();
        };

        if all {
            level
                .section_list
                .items()
                .iter()
                .filter_map(|item| item.as_content())
                .filter_map(|item| match item {
                    DetailItem::Song(song) => Some(Enqueue::Song { song: song.clone() }),
                    _ => None,
                })
                .collect()
        } else {
            // Get marked items or selected item
            let marked = level.section_list.marked_items();
            if !marked.is_empty() {
                marked
                    .iter()
                    .filter_map(|item| match item {
                        DetailItem::Song(song) => Some(Enqueue::Song { song: song.clone() }),
                        _ => None,
                    })
                    .collect()
            } else if let Some(item) = level.section_list.selected_item() {
                match item {
                    DetailItem::Song(song) => vec![Enqueue::Song { song: song.clone() }],
                    _ => Vec::new(),
                }
            } else {
                Vec::new()
            }
        }
    }

    fn add_to_queue(&self, ctx: &Ctx, enqueue: Vec<Enqueue>, play: bool) {
        if enqueue.is_empty() {
            return;
        }

        let songs: Vec<Song> = enqueue
            .iter()
            .filter_map(|e| match e {
                Enqueue::Song { song } => Some(song.clone()),
                _ => None,
            })
            .collect();

        if songs.is_empty() {
            return;
        }

        let count = songs.len();
        if play {
            // Play immediately (replace queue and play)
            ctx.queue_mutator().play(PlayIntent::replace_and_play(songs, 0, false, None));
        } else {
            // Add to queue without playing
            ctx.queue_mutator().play(PlayIntent::add_last(songs));
        }

        let _ = ctx.render();
        log::info!("Added {} item(s) to queue", count);
    }

    // ========== INPUT PHASE ==========

    /// Handle input phase key events
    fn handle_search_phase(&mut self, event: &mut KeyEvent, ctx: &mut Ctx) -> Result<()> {
        let config = &ctx.config;

        if let Some(action) = event.as_common_action(ctx) {
            match action {
                CommonAction::Down => {
                    if config.wrap_navigation {
                        self.inputs.next();
                    } else {
                        self.inputs.next_non_wrapping();
                    }
                    ctx.render()?;
                }
                CommonAction::Up => {
                    if config.wrap_navigation {
                        self.inputs.prev();
                    } else {
                        self.inputs.prev_non_wrapping();
                    }
                    ctx.render()?;
                }
                CommonAction::Right if self.view.has_content() => {
                    self.phase = Phase::BrowseResults;
                    ctx.render()?;
                }
                CommonAction::Confirm => {
                    self.search(ctx);
                    ctx.render()?;
                }
                CommonAction::FocusInput => {
                    self.inputs.enter_insert_mode();
                    ctx.render()?;
                }
                CommonAction::Top => {
                    self.inputs.first();
                    ctx.render()?;
                }
                CommonAction::Bottom => {
                    self.inputs.last();
                    ctx.render()?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    // ========== BROWSE PHASE ==========

    /// Handle browse results phase key events
    fn handle_browse_phase(&mut self, event: &mut KeyEvent, ctx: &mut Ctx) -> Result<()> {
        use crate::{
            domain::{DetailItem, content::ContentType},
            ui::widgets::content_view::ContentAction,
        };

        // Use unified ContentView key handling
        match self.view.handle_key(event, ctx) {
            ContentAction::Handled => {
                ctx.render()?;
            }
            ContentAction::Back => {
                // If at root of content stack, return to Search phase
                if self.view.stack_depth() <= 1 {
                    self.phase = Phase::Search;
                } else {
                    // This shouldn't happen if ContentView handles popping properly,
                    // but just in case, go back to Search
                    self.phase = Phase::Search;
                }
                ctx.render()?;
            }
            ContentAction::Activate(item) => {
                // PANE INTERPRETS: What does activation mean for this item?
                self.resolve_action(ctx, item)?;
            }
            ContentAction::PlayScope(item) => {
                if matches!(self.resolve_play_scope_action(ctx, item), PaneAction::Handled) {
                    ctx.render()?;
                }
            }
            ContentAction::Mark(items) => {
                // Marks are handled internally by SectionList, nothing to do
                ctx.render()?;
            }
            ContentAction::MoveUp(_) | ContentAction::MoveDown(_) | ContentAction::Delete(_) => {
                // Move/Delete not applicable in SearchPane - search results are
                // read-only
            }
            ContentAction::Enqueue(items) => {
                // 'a' key: Add to queue without playing
                let enqueue_items: Vec<Enqueue> = items
                    .iter()
                    .filter_map(|i| i.as_song())
                    .map(|song| Enqueue::Song { song: song.clone() })
                    .collect();
                if !enqueue_items.is_empty() {
                    self.add_to_queue(ctx, enqueue_items, false);
                }
            }
            ContentAction::Passthrough => {}
        }

        // NOTE: All actions are now handled via ContentView's typed action system
        // above. Previously there was a redundant CommonAction check here that
        // caused duplicate handling. See Task-49 for details.

        Ok(())
    }

    /// Interpret what activation means for a DetailItem in SearchPane.
    ///
    /// - Song: Play it (with marked songs if any), or toggle pause if same song
    /// - Ref (Artist/Album/Playlist): Navigate to detail view
    fn resolve_action(&mut self, ctx: &mut Ctx, item: DetailItem) -> Result<()> {
        use crate::domain::content::ContentType;

        match item {
            DetailItem::Song(song) => {
                // Check for marked items first
                if let Some(level) = self.view.current() {
                    if level.section_list.has_marked() {
                        let songs: Vec<_> = level
                            .section_list
                            .marked_items()
                            .iter()
                            .filter_map(|item| item.as_song().cloned())
                            .collect();
                        if !songs.is_empty() {
                            let start_index =
                                songs.iter().position(|s| s.uri == song.uri).unwrap_or(0);
                            self.play_all_songs(ctx, songs, start_index);
                            ctx.render()?;
                            return Ok(());
                        }
                    }
                }

                // Task-50: Check if this song is already playing - toggle pause instead
                if let Some((_, current_song)) = ctx.find_current_song_in_queue() {
                    if current_song.uri == song.uri {
                        // Same song - toggle pause/play
                        ctx.command(|client| {
                            client.pause_toggle()?;
                            Ok(())
                        });
                        ctx.render()?;
                        return Ok(());
                    }
                }

                // Different song - clear queue, add, and play
                self.play_song(ctx, song);
                ctx.render()?;
            }
            DetailItem::Ref(content_ref) => {
                // Navigate to entity detail
                match content_ref.content_type {
                    ContentType::Artist => self.fetch_artist_detail(ctx, content_ref.id),
                    ContentType::Album => self.fetch_album_detail(ctx, content_ref.id),
                    ContentType::Playlist => self.fetch_playlist_detail(ctx, content_ref.id),
                    _ => {} // Not navigable
                }
            }
        }
        Ok(())
    }

    /// Play all songs starting from index
    fn play_all_songs(&self, ctx: &Ctx, songs: Vec<Song>, start_index: usize) {
        if !songs.is_empty() {
            let query = self.get_current_query_string();
            ctx.queue_mutator().play(PlayIntent::replace_and_play(
                songs,
                start_index,
                false,
                Some(ContextSource::Search { query }),
            ));
        }
    }

    /// Convert a DetailItem to a PaneAction based on SearchPane context.
    fn action_for_item(&self, item: DetailItem) -> PaneAction {
        use crate::domain::content::ContentType;

        match item {
            DetailItem::Song(song) => {
                // Check for marked items
                if let Some(level) = self.view.current() {
                    if level.section_list.has_marked() {
                        let songs: Vec<_> = level
                            .section_list
                            .marked_items()
                            .iter()
                            .filter_map(|i| i.as_song().cloned())
                            .collect();
                        if !songs.is_empty() {
                            let start_index =
                                songs.iter().position(|s| s.uri == song.uri).unwrap_or(0);
                            return PaneAction::PlayAll { songs, start_index };
                        }
                    }
                }
                PaneAction::Play(song)
            }
            DetailItem::Ref(content_ref) => {
                let entity_type = match content_ref.content_type {
                    ContentType::Artist => DetailId::Artist,
                    ContentType::Album => DetailId::Album,
                    ContentType::Playlist => DetailId::Playlist,
                    _ => return PaneAction::Handled,
                };
                PaneAction::NavigateTo(EntityRef {
                    entity_type,
                    id: content_ref.id,
                    name: content_ref.name,
                })
            }
        }
    }

    fn play_song(&self, ctx: &Ctx, song: Song) {
        let query = self.get_current_query_string();
        ctx.queue_mutator().play(PlayIntent::replace_and_play(
            vec![song],
            0,
            false,
            Some(ContextSource::Search { query }),
        ));
    }

    fn resolve_play_scope_action(&mut self, ctx: &mut Ctx, item: DetailItem) -> PaneAction {
        let Some(level) = self.view.current() else {
            return PaneAction::Handled;
        };

        if level.section_list.has_marked() {
            let songs: Vec<_> = level
                .section_list
                .marked_items()
                .iter()
                .filter_map(|i| i.as_song().cloned())
                .collect();

            if !songs.is_empty() {
                let query = self.get_current_query_string();
                ctx.queue_mutator().play(PlayIntent::replace_and_play(
                    songs,
                    0,
                    ctx.status.random,
                    Some(ContextSource::Search { query }),
                ));
                if let Some(level) = self.view.current_mut() {
                    level.section_list.clear_marks();
                }
                status_info!("Play selected songs");
                return PaneAction::Handled;
            }
        }

        if let DetailItem::Ref(content_ref) = item {
            if matches!(content_ref.content_type, ContentType::Album | ContentType::Playlist) {
                let entity_type = match content_ref.content_type {
                    ContentType::Album => DetailId::Album,
                    ContentType::Playlist => DetailId::Playlist,
                    _ => unreachable!(),
                };
                return PaneAction::PlayRef(EntityRef {
                    entity_type,
                    id: content_ref.id,
                    name: content_ref.name,
                });
            }
        }

        status_info!("Play scope only supports marked songs on this page");
        PaneAction::Handled
    }

    fn fetch_playlist_detail(&self, ctx: &Ctx, playlist_id: String) {
        ctx.query().id("fetch_playlist_v2").target(PaneType::Search).query(move |client| {
            use crate::{
                backends::api::{ContentType, Discovery, Item},
                domain::content::ContentDetails,
            };

            let item = Item {
                id: playlist_id.clone(),
                content_type: ContentType::Playlist,
                title: String::new(),
                subtitle: None,
                thumbnail: None,
                duration: None,
                queue_id: None,
            };

            match client.details(&item)? {
                ContentDetails::Playlist(p) => Ok(QueryResult::PlaylistDetail(p)),
                _ => anyhow::bail!("Expected playlist details"),
            }
        });
    }

    fn fetch_album_detail(&self, ctx: &Ctx, album_id: String) {
        ctx.query().id("fetch_album_v2").target(PaneType::Search).query(move |client| {
            use crate::{
                backends::api::{ContentType, Discovery, Item},
                domain::content::ContentDetails,
            };

            let item = Item {
                id: album_id.clone(),
                content_type: ContentType::Album,
                title: String::new(),
                subtitle: None,
                thumbnail: None,
                duration: None,
                queue_id: None,
            };

            match client.details(&item)? {
                ContentDetails::Album(a) => Ok(QueryResult::AlbumDetail(a)),
                _ => anyhow::bail!("Expected album details"),
            }
        });
    }

    fn fetch_artist_detail(&self, ctx: &Ctx, artist_id: String) {
        ctx.query().id("fetch_artist_v2").target(PaneType::Search).query(move |client| {
            use crate::{
                backends::api::{ContentType, Discovery, Item},
                domain::content::ContentDetails,
            };

            let item = Item {
                id: artist_id.clone(),
                content_type: ContentType::Artist,
                title: String::new(),
                subtitle: None,
                thumbnail: None,
                duration: None,
                queue_id: None,
            };

            match client.details(&item)? {
                ContentDetails::Artist(a) => Ok(QueryResult::ArtistDetail(a)),
                _ => anyhow::bail!("Expected artist details"),
            }
        });
    }

    // ========== PUBLIC NAVIGATION API ==========

    /// Navigate to content from external source (e.g., queue modal).
    ///
    /// This allows other parts of the UI to trigger navigation into
    /// artist/album/playlist details without going through search.
    pub fn navigate_to(&mut self, id: String, kind: ContentType, title_hint: String, ctx: &Ctx) {
        // Ensure we're in browse mode
        self.phase = Phase::BrowseResults;

        // If stack is empty, clear any existing content
        if !self.view.has_content() {
            self.view.clear();
        }

        // Trigger fetch based on content type
        match kind {
            ContentType::Artist => self.fetch_artist_detail(ctx, id),
            ContentType::Album => self.fetch_album_detail(ctx, id),
            ContentType::Playlist => self.fetch_playlist_detail(ctx, id),
            _ => {
                log::warn!("NavigateTo: unsupported content type {:?}", kind);
            }
        }

        log::info!("NavigateTo: {} ({})", title_hint, kind_to_string(kind));
    }

    // ========== RENDERING ==========

    /// Reorder search results by config section order.
    /// This ensures top_results appears first (if configured), followed by
    /// songs, artists, etc.
    fn reorder_by_config_sections(
        data: Vec<crate::domain::MediaItem>,
        config_sections: &[String],
    ) -> Vec<DetailItem> {
        use std::collections::HashMap;

        use crate::domain::media_item::{Displayable, MediaItem};

        // Phase 1: Group items by section (using headers as markers)
        let mut sections: HashMap<String, Vec<MediaItem>> = HashMap::new();
        let mut current_section = String::from("unknown");

        // Map header titles to config section names
        fn header_to_section(title: &str) -> String {
            match title.to_lowercase().as_str() {
                "top result" | "top results" => "top_results".to_string(),
                "songs" => "songs".to_string(),
                "artists" => "artists".to_string(),
                "albums" => "albums".to_string(),
                "playlists" | "featured playlists" | "community playlists" => {
                    "playlists".to_string()
                }
                "videos" => "videos".to_string(),
                other => other.to_lowercase().replace(" ", "_"),
            }
        }

        fn section_display_name(section: &str) -> &'static str {
            match section {
                "top_results" => "Top Results",
                "songs" => "Songs",
                "artists" => "Artists",
                "albums" => "Albums",
                "playlists" => "Playlists",
                "videos" => "Videos",
                _ => "Other",
            }
        }

        // Process items, tracking current section
        for item in data {
            match &item {
                MediaItem::Header { title } => {
                    // Header marks start of new section
                    current_section = header_to_section(title);
                }
                _ => {
                    // Regular item - add to current section
                    sections.entry(current_section.clone()).or_default().push(item);
                }
            }
        }

        // Log what we found per section
        let section_counts: Vec<String> =
            sections.iter().map(|(k, v)| format!("{}:{}", k, v.len())).collect();
        log::info!("[SEARCH_V2] Sections found: {}", section_counts.join(", "));

        // Phase 2: Build display list based on config order
        let mut result: Vec<DetailItem> = Vec::new();

        for section in config_sections {
            if let Some(items) = sections.get_mut(section) {
                if !items.is_empty() {
                    // Add section header as DetailItem
                    result.push(DetailItem::header(section_display_name(section)));
                    // Add items in order
                    for item in items.drain(..) {
                        result.push(DetailItem::from(item));
                    }
                }
            }
        }

        // Add any remaining items not in config (e.g., "videos" if not configured)
        for (section, mut items) in sections.into_iter() {
            if !items.is_empty() && !config_sections.contains(&section) {
                result.push(DetailItem::header(section_display_name(&section)));
                for item in items.drain(..) {
                    result.push(DetailItem::from(item));
                }
            }
        }

        log::info!(
            "[SEARCH_V2] Reordered {} items by config sections: {:?}",
            result.len(),
            config_sections
        );
        result
    }

    /// Apply config-based ordering to sections (presentation concern).
    ///
    /// This implements the ADR-section-as-container pattern:
    /// - Backend returns sections in native order
    /// - UI applies config ordering as a presentation concern
    fn apply_config_order(
        sections: Vec<crate::domain::search::SearchSection>,
        config_order: &[String],
    ) -> Vec<crate::domain::search::SearchSection> {
        use std::collections::HashMap;

        // Build a map of key -> section for quick lookup
        let mut section_map: HashMap<String, crate::domain::search::SearchSection> =
            sections.into_iter().map(|s| (s.key.clone(), s)).collect();

        let mut result = Vec::new();

        // Add sections in config order
        for key in config_order {
            if let Some(section) = section_map.remove(key) {
                if !section.items.is_empty() {
                    result.push(section);
                }
            }
        }

        // Add any remaining sections not in config (e.g., "videos" if not configured)
        for (_, section) in section_map {
            if !section.items.is_empty() {
                result.push(section);
            }
        }

        log::info!(
            "[SEARCH_V2] Applied config order: {:?} -> {} sections",
            config_order,
            result.len()
        );
        result
    }

    /// Convert structured sections to flat DetailItems with headers.
    ///
    /// This is a bridge for the existing SearchResultsContent which uses flat
    /// items. Eventually, SearchResultsContent should be updated to store
    /// sections directly.
    fn sections_to_detail_items(
        sections: Vec<crate::domain::search::SearchSection>,
    ) -> Vec<DetailItem> {
        let section_count = sections.len();
        let mut result = Vec::new();

        for section in sections {
            // Add header for this section
            result.push(DetailItem::header(&section.title));

            // Add items
            for item in section.items {
                result.push(DetailItem::from(item));
            }
        }

        log::info!(
            "[SEARCH_V2] Converted {} sections to {} DetailItems",
            section_count,
            result.len()
        );
        result
    }

    /// Get current search query string from focused input
    fn get_current_query_string(&self) -> String {
        self.inputs
            .inputs
            .iter()
            .find_map(|input| match input {
                InputType::Textbox(TextboxInput { value, filter_key: Some(key), .. })
                    if !value.is_empty() && key == "any" =>
                {
                    Some(value.clone())
                }
                _ => None,
            })
            .unwrap_or_default()
    }

    /// Render the search inputs column
    fn render_inputs(&mut self, frame: &mut Frame, area: Rect, _ctx: &Ctx) {
        // Input groups implement Widget trait, render directly
        frame.render_widget(&mut self.inputs, area);
    }

    /// Render the results column using InteractiveListView
    fn render_results(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) {
        let config = &ctx.config;

        if self.view.has_content() {
            // Render the current content view
            self.view.render(frame, area, ctx);
        } else {
            // Empty state
            let block = Block::default()
                .borders(Borders::ALL)
                .title("Results")
                .border_style(config.theme.borders_style);
            frame.render_widget(block, area);
        }
    }

    /// Render the preview column showing selected item details
    fn render_preview(&self, frame: &mut Frame, area: Rect, ctx: &Ctx) {
        let config = &ctx.config;

        // Get selected item from ContentView
        if let Some(level) = self.view.current() {
            if let Some(item) = level.section_list.selected_item() {
                // Only show preview for songs
                if let Some(song) = item.as_song() {
                    let preview = song.to_preview(
                        config.theme.preview_label_style,
                        config.theme.preview_metadata_group_style,
                        ctx,
                    );
                    let mut result = Vec::new();
                    for group in preview {
                        if let Some(name) = group.name {
                            result.push(ListItem::new(name).yellow().bold());
                        }
                        result.extend(group.items.clone());
                        result.push(ListItem::new(Span::raw("")));
                    }
                    let preview_widget = List::new(result).style(config.as_text_style());
                    frame.render_widget(preview_widget, area);
                } else if let Some(content_ref) = item.as_content_ref() {
                    // Show basic info for content refs
                    let mut lines = vec![ListItem::new(Span::styled(
                        content_ref.name.clone(),
                        config.theme.highlighted_item_style,
                    ))];
                    if let Some(subtitle) = &content_ref.subtitle {
                        lines.push(ListItem::new(Span::raw(subtitle.clone())));
                    }
                    let content_type_str = match content_ref.content_type {
                        ContentType::Artist => "Artist",
                        ContentType::Album => "Album",
                        ContentType::Playlist => "Playlist",
                        ContentType::Video => "Video",
                        _ => "Content",
                    };
                    lines.push(ListItem::new(Span::styled(
                        format!("Type: {}", content_type_str),
                        Style::default().fg(Color::DarkGray),
                    )));
                    let preview_widget = List::new(lines).style(config.as_text_style());
                    frame.render_widget(preview_widget, area);
                }
            }
        }
    }
}

impl Drop for SearchPaneV2 {
    fn drop(&mut self) {
        let generation = self.request_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut debounce) = self.debounce.lock() {
            debounce.invalidate();
        }
        self.request_epoch.store(generation, Ordering::Release);
    }
}

impl Pane for SearchPaneV2 {
    fn render(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) -> Result<()> {
        let widths = &ctx.config.theme.column_widths;
        let has_results = self.view.has_content();
        let layout = SearchLayout::compute(area, self.phase, has_results, widths);

        match (layout.input, layout.results, layout.preview) {
            (Some(input), None, None) => {
                self.render_inputs(frame, input, ctx);

                if self.phase == Phase::Search && self.autocomplete.showing {
                    self.autocomplete.render(frame, input, ctx);
                }
            }
            (Some(input_raw), Some(results_raw), None) => {
                frame.render_widget(
                    Block::default()
                        .borders(Borders::RIGHT)
                        .border_style(ctx.config.theme.borders_style),
                    input_raw,
                );
                let input = Rect { width: input_raw.width.saturating_sub(1), ..input_raw };
                self.render_inputs(frame, input, ctx);
                self.render_results(frame, results_raw, ctx);

                if self.phase == Phase::Search && self.autocomplete.showing {
                    self.autocomplete.render(frame, input_raw, ctx);
                }
            }
            (Some(input_raw), Some(results_raw), Some(preview)) => {
                frame.render_widget(
                    Block::default()
                        .borders(Borders::RIGHT)
                        .border_style(ctx.config.theme.borders_style),
                    input_raw,
                );
                frame.render_widget(
                    Block::default()
                        .borders(Borders::RIGHT)
                        .border_style(ctx.config.theme.borders_style),
                    results_raw,
                );
                let input = Rect { width: input_raw.width.saturating_sub(1), ..input_raw };
                let results = Rect { width: results_raw.width.saturating_sub(1), ..results_raw };

                self.render_inputs(frame, input, ctx);
                self.render_results(frame, results, ctx);
                self.render_preview(frame, preview, ctx);

                if self.phase == Phase::Search && self.autocomplete.showing {
                    self.autocomplete.render(frame, input_raw, ctx);
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn handle_action(&mut self, event: &mut KeyEvent, ctx: &mut Ctx) -> Result<()> {
        use crossterm::event::KeyCode;

        // Handle insert mode first (when typing in text fields)
        if self.phase == Phase::Search && self.inputs.insert_mode {
            // Store old query for debouncing
            let old_query = self.get_current_query_string();
            event.stop_propagation();

            match resolve_edit_command(event) {
                EditCommand::Cancel => {
                    self.inputs.insert_mode = false;
                    self.invalidate_requests();
                    if let InputType::Numberbox(TextboxInput { value, cursor, .. }) =
                        self.inputs.focused_mut()
                    {
                        if value.is_empty() {
                            value.push('0');
                            *cursor = value.chars().count();
                        }
                    }
                    ctx.render()?;
                }
                EditCommand::Accept => {
                    // If showing suggestions and one is selected, use it
                    if self.autocomplete.showing {
                        if let Some(idx) = self.autocomplete.state.selected() {
                            if let Some(suggestion) =
                                self.autocomplete.suggestions.get(idx).cloned()
                            {
                                if let InputType::Textbox(TextboxInput { value, cursor, .. }) =
                                    self.inputs.focused_mut()
                                {
                                    *value = suggestion;
                                    *cursor = value.chars().count();
                                }
                                self.autocomplete.showing = false;
                                self.search(ctx);
                                ctx.render()?;
                                return Ok(());
                            }
                        }
                    }

                    self.inputs.insert_mode = false;
                    self.autocomplete.showing = false;
                    if let InputType::Numberbox(TextboxInput { value, cursor, .. }) =
                        self.inputs.focused_mut()
                    {
                        if value.is_empty() {
                            value.push('0');
                            *cursor = value.chars().count();
                        }
                    }
                    // Trigger search after confirming input
                    self.search(ctx);
                    ctx.render()?;
                }
                EditCommand::SuggestionsDown if self.autocomplete.showing => {
                    let len = self.autocomplete.suggestions.len();
                    if len > 0 {
                        let next = self.autocomplete.state.selected().map_or(0, |i| (i + 1) % len);
                        self.autocomplete.state.select(Some(next));
                        ctx.render()?;
                    }
                }
                EditCommand::SuggestionsUp if self.autocomplete.showing => {
                    let len = self.autocomplete.suggestions.len();
                    if len > 0 {
                        let prev = self
                            .autocomplete
                            .state
                            .selected()
                            .map_or(len - 1, |i| (i + len - 1) % len);
                        self.autocomplete.state.select(Some(prev));
                        ctx.render()?;
                    }
                }
                command => {
                    let mut changed = false;
                    match self.inputs.focused_mut() {
                        InputType::Textbox(TextboxInput { value, cursor, .. }) => {
                            changed = apply_edit_command(command, value, cursor, false);
                        }
                        InputType::Numberbox(TextboxInput { value, cursor, .. }) => {
                            changed = apply_edit_command(command, value, cursor, true);
                        }
                        _ => {}
                    }

                    if changed {
                        ctx.render()?;
                    }
                }
            }

            // Check if query changed and trigger suggestions
            let new_query = self.get_current_query_string();
            if new_query != old_query {
                let (generation, should_schedule) = self.edit_query(new_query.clone());
                self.autocomplete.set_query(new_query.clone());
                self.autocomplete.clear();
                if should_schedule {
                    self.schedule_suggestions(ctx, new_query, generation);
                }
            }

            return Ok(());
        }

        // Normal phase handling
        match self.phase {
            Phase::Search => self.handle_search_phase(event, ctx),
            Phase::BrowseResults => self.handle_browse_phase(event, ctx),
        }
    }

    fn on_event(&mut self, _event: &mut UiEvent, _is_visible: bool, _ctx: &Ctx) -> Result<()> {
        Ok(())
    }

    fn on_query_finished(
        &mut self,
        id: &'static str,
        data: QueryResult,
        _is_visible: bool,
        ctx: &Ctx,
    ) -> Result<()> {
        let Some(data) = self.unwrap_scoped_completion(id, data) else {
            return Ok(());
        };
        match (id, data) {
            // NEW: Handle sectioned search results (ADR-section-as-container)
            (SEARCH_ID, QueryResult::SearchResultSectioned(results)) => {
                // Apply config ordering (presentation concern - UI layer only)
                let ordered_sections =
                    Self::apply_config_order(results.sections, &ctx.config.search.sections);

                // Convert sections to DetailItems for existing SearchResultsContent
                let items = Self::sections_to_detail_items(ordered_sections);

                // Clear stack and set new root
                self.view.clear();
                self.view.push(SearchableContent::results("Results", items));

                self.phase = Phase::BrowseResults;
            }
            // LEGACY: Handle flat search results (backward compatibility)
            ("search_v2", QueryResult::SearchResult { data }) => {
                // Reorder by config sections (top_results first, then songs, artists, etc.)
                let items = Self::reorder_by_config_sections(data, &ctx.config.search.sections);

                // Clear stack and set new root
                self.view.clear();
                self.view.push(SearchableContent::results("Results", items));

                self.phase = Phase::BrowseResults;
            }
            ("fetch_playlist_v2", QueryResult::PlaylistDetail(details)) => {
                // Push playlist content to stack
                self.view.push(SearchableContent::Playlist(details));
            }
            ("fetch_album_v2", QueryResult::AlbumDetail(details)) => {
                // Push album content to stack
                self.view.push(SearchableContent::Album(details));
            }
            ("fetch_artist_v2", QueryResult::ArtistDetail(details)) => {
                // Push artist content to stack
                self.view.push(SearchableContent::Artist(details));
            }
            (SUGGESTIONS_ID, QueryResult::SearchSuggestions(suggestions)) => {
                self.apply_autocomplete_suggestions(suggestions);
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_mouse_event(&mut self, _event: MouseEvent, _ctx: &Ctx) -> Result<()> {
        // TODO: Mouse support
        Ok(())
    }

    fn on_hide(&mut self, _ctx: &Ctx) -> Result<()> {
        self.invalidate_requests();
        Ok(())
    }
}

// =============================================================================
// NEW ARCHITECTURE: NavigatorPane + TabPane Implementation
// =============================================================================
//
// These implementations allow SearchPaneV2 to work with the new Navigator
// system while preserving ALL existing functionality from the legacy Pane
// trait.

impl NavigatorPane for SearchPaneV2 {
    fn id(&self) -> PaneId {
        PaneId::Tab(TabId::Search)
    }

    fn mode(&self) -> InputMode {
        // Derive mode from current state
        if self.phase == Phase::Search && self.inputs.insert_mode {
            InputMode::Edit
        } else if self.phase == Phase::BrowseResults {
            return self.view.mode();
        } else {
            InputMode::Normal
        }
    }

    fn render(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) -> Result<()> {
        // Delegate to existing Pane::render implementation
        Pane::render(self, frame, area, ctx)
    }

    fn handle_key(&mut self, key: &mut KeyEvent, ctx: &mut Ctx) -> Result<PaneAction> {
        let mode = self.mode();

        match mode {
            InputMode::Edit => {
                // In text input mode - delegate to legacy handler
                Pane::handle_action(self, key, ctx)?;
                return Ok(PaneAction::Handled);
            }

            InputMode::Find => {
                // Find mode is handled by ContentView
                use crate::ui::widgets::content_view::ContentAction;
                match self.view.handle_key(key, ctx) {
                    ContentAction::Handled => return Ok(PaneAction::Handled),
                    _ => {
                        // Shouldn't happen in find mode
                        return Ok(PaneAction::Handled);
                    }
                }
            }

            InputMode::Normal => {
                match self.phase {
                    Phase::Search => {
                        // In search input phase - most keys go to legacy handler
                        // But we handle Esc specially for Navigator integration
                        if matches!(key.code(), KeyCode::Esc) {
                            // In search phase, Esc might mean "go back to previous pane"
                            // if there's nothing to cancel
                            self.invalidate_requests();
                            key.stop_propagation();
                            return Ok(PaneAction::BackPane);
                        }

                        // Delegate to legacy for navigation, confirm, etc.
                        Pane::handle_action(self, key, ctx)?;
                        return Ok(PaneAction::Handled);
                    }

                    Phase::BrowseResults => {
                        // Use unified ContentView key handling
                        use crate::{
                            domain::{DetailItem, content::ContentType},
                            ui::widgets::content_view::ContentAction,
                        };

                        // Handle Esc specifically for phase transition
                        if matches!(key.code(), KeyCode::Esc) {
                            // Try to let ContentView handle it first (clear filter)
                            match self.view.handle_key(key, ctx) {
                                ContentAction::Handled => return Ok(PaneAction::Handled),
                                ContentAction::Back => {
                                    // At root of content stack - return to Search phase
                                    if self.view.stack_depth() <= 1 {
                                        self.phase = Phase::Search;
                                        key.stop_propagation();
                                        return Ok(PaneAction::Handled);
                                    }

                                    // Should have popped stack internally
                                    return Ok(PaneAction::Handled);
                                }
                                _ => {}
                            }
                        }

                        // Handle other keys
                        match self.view.handle_key(key, ctx) {
                            ContentAction::Handled => return Ok(PaneAction::Handled),
                            ContentAction::Back => {
                                // If at root of content stack, return to Search phase
                                if self.view.stack_depth() <= 1 {
                                    self.phase = Phase::Search;
                                    key.stop_propagation();
                                    return Ok(PaneAction::Handled);
                                }

                                // Should have popped stack internally
                                return Ok(PaneAction::Handled);
                            }
                            ContentAction::Activate(item) => {
                                // Interpret activation in pane context
                                return Ok(self.action_for_item(item));
                            }
                            ContentAction::PlayScope(item) => {
                                return Ok(self.resolve_play_scope_action(ctx, item));
                            }
                            ContentAction::Mark(_) => return Ok(PaneAction::Handled),
                            ContentAction::MoveUp(_)
                            | ContentAction::MoveDown(_)
                            | ContentAction::Delete(_) => {
                                // Not applicable in SearchPane
                                return Ok(PaneAction::Handled);
                            }
                            ContentAction::Enqueue(items) => {
                                // 'a' key: Add to queue without playing
                                let songs: Vec<crate::domain::Song> =
                                    items.iter().filter_map(|i| i.as_song()).cloned().collect();
                                if !songs.is_empty() {
                                    // Use the action system for enqueue
                                    return Ok(PaneAction::Enqueue(songs));
                                }
                                return Ok(PaneAction::Handled);
                            }
                            ContentAction::Passthrough => {
                                return Ok(PaneAction::Handled);
                            }
                        }
                    }
                }
            }
        }
    }

    fn on_query_finished(
        &mut self,
        id: &'static str,
        data: crate::QueryResult,
        ctx: &Ctx,
    ) -> Result<()> {
        let Some(data) = self.unwrap_scoped_completion(id, data) else {
            return Ok(());
        };
        // Delegate to the Pane implementation's logic
        match (id, data) {
            // NEW: Handle sectioned search results (ADR-section-as-container)
            (SEARCH_ID, crate::QueryResult::SearchResultSectioned(results)) => {
                // Apply config ordering (presentation concern - UI layer only)
                let ordered_sections =
                    Self::apply_config_order(results.sections, &ctx.config.search.sections);

                // Convert sections to DetailItems for existing SearchResultsContent
                let items = Self::sections_to_detail_items(ordered_sections);

                self.view.clear();
                self.view.push(SearchableContent::results("Results", items));
                self.phase = Phase::BrowseResults;
            }
            // LEGACY: Handle flat search results (backward compatibility)
            ("search_v2", crate::QueryResult::SearchResult { data }) => {
                // Reorder by config sections (top_results first, then songs, artists, etc.)
                let items = Self::reorder_by_config_sections(data, &ctx.config.search.sections);

                self.view.clear();
                self.view.push(SearchableContent::results("Results", items));
                self.phase = Phase::BrowseResults;
            }
            ("fetch_playlist_v2", crate::QueryResult::PlaylistDetail(details)) => {
                self.view.push(SearchableContent::Playlist(details));
            }
            ("fetch_album_v2", crate::QueryResult::AlbumDetail(details)) => {
                self.view.push(SearchableContent::Album(details));
            }
            ("fetch_artist_v2", crate::QueryResult::ArtistDetail(details)) => {
                self.view.push(SearchableContent::Artist(details));
            }
            (SUGGESTIONS_ID, crate::QueryResult::SearchSuggestions(suggestions)) => {
                self.apply_autocomplete_suggestions(suggestions);
            }
            _ => {}
        }
        Ok(())
    }
}

impl TabPane for SearchPaneV2 {
    fn tab_id(&self) -> TabId {
        TabId::Search
    }

    fn current_stage(&self) -> &str {
        match self.phase {
            Phase::Search => "Input",
            Phase::BrowseResults => {
                // Show stack path as stage indicator
                if self.view.stack_depth() > 1 {
                    "Browse" // Deep in stack
                } else {
                    "Results" // At root results
                }
            }
        }
    }

    fn can_go_back_stage(&self) -> bool {
        match self.phase {
            Phase::Search => false,
            Phase::BrowseResults => {
                // Can go back if in stack or if at results (can go to Input)
                self.view.stack_depth() > 1 || self.phase == Phase::BrowseResults
            }
        }
    }

    fn go_back_stage(&mut self) -> bool {
        match self.phase {
            Phase::Search => false,
            Phase::BrowseResults => {
                if self.view.can_pop() {
                    self.view.pop();
                    true
                } else {
                    // At root results, go back to input phase
                    self.phase = Phase::Search;
                    true
                }
            }
        }
    }
}

#[cfg(test)]
mod search_scheduling_tests {
    use super::*;
    use crate::{
        backends::messaging::ClientRequest,
        tests::fixtures::ctx_with_channels_and_receiver,
    };
    use crossbeam::channel::unbounded;

    fn harness() -> (Ctx, crossbeam::channel::Receiver<ClientRequest>, SearchPaneV2) {
        let channels = (unbounded(), unbounded());
        let (ctx, rx) = ctx_with_channels_and_receiver(channels.0, channels.1);
        let pane = SearchPaneV2::new(&ctx);
        (ctx, rx, pane)
    }

    #[test]
    fn production_suggestion_job_sends_only_latest_due_edit_to_real_request_channel() {
        let (ctx, rx, mut pane) = harness();
        pane.autocomplete.set_query("old".into());
        pane.autocomplete.update("old".into(), vec!["old suggestion".into()]);
        let (old_generation, _) = pane.edit_query_at("ab".into(), 0);
        pane.autocomplete.clear();
        let old_job = pane.suggestion_job("ab".into(), old_generation, ctx.client_request_sender.clone());
        let (generation, _) = pane.edit_query_at("abc".into(), 80);
        pane.autocomplete.clear();
        let latest_job = pane.suggestion_job("abc".into(), generation, ctx.client_request_sender.clone());
        assert!(pane.autocomplete.suggestions.is_empty());
        old_job(230).unwrap();
        latest_job(229).unwrap();
        assert!(rx.try_recv().is_err());

        let (generation, _) = pane.edit_query_at("abc".into(), 80);
        let job = pane.suggestion_job("abc".into(), generation, ctx.client_request_sender.clone());
        job(230).unwrap();
        let ClientRequest::ScopedSearch(request) = rx.try_recv().unwrap() else { panic!("expected scoped request") };
        assert_eq!(request.owner, pane.request_owner);
        assert_eq!(request.generation, generation);
        assert_eq!(request.role, ScopedSearchRole::Suggestion);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn production_suggestion_job_is_invalidated_by_hide_and_drop() {
        let (ctx, rx, mut pane) = harness();
        let (generation, _) = pane.edit_query_at("ab".into(), 0);
        let job = pane.suggestion_job("ab".into(), generation, ctx.client_request_sender.clone());
        Pane::on_hide(&mut pane, &ctx).unwrap();
        job(150).unwrap();
        assert!(rx.try_recv().is_err());

        let (generation, _) = pane.edit_query_at("ab".into(), 200);
        let job = pane.suggestion_job("ab".into(), generation, ctx.client_request_sender.clone());
        drop(pane);
        job(350).unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn escape_backpane_invalidates_captured_timer_before_navigation_result() {
        use crossterm::event::{KeyCode as CKeyCode, KeyEvent as CKeyEvent, KeyModifiers};
        let (mut ctx, rx, mut pane) = harness();
        pane.inputs.insert_mode = false;
        let (generation, _) = pane.edit_query_at("ab".into(), 0);
        let job = pane.suggestion_job("ab".into(), generation, ctx.client_request_sender.clone());
        let mut key = crate::shared::key_event::KeyEvent::from(CKeyEvent::new(CKeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(NavigatorPane::handle_key(&mut pane, &mut key, &mut ctx).unwrap(), PaneAction::BackPane));
        job(150).unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn submit_queues_one_explicit_search_and_invalidates_captured_suggestion() {
        let (ctx, rx, mut pane) = harness();
        set_query(&mut pane, "query");
        let (generation, _) = pane.edit_query_at("query".into(), 0);
        let suggestion = pane.suggestion_job("query".into(), generation, ctx.client_request_sender.clone());
        pane.search(&ctx);
        let ClientRequest::ScopedSearch(explicit) = rx.try_recv().unwrap() else { panic!("expected explicit search") };
        assert_eq!(explicit.role, ScopedSearchRole::Explicit);
        suggestion(150).unwrap();
        assert!(rx.try_recv().is_err());
        pane.search(&ctx);
        let ClientRequest::ScopedSearch(repeated) = rx.try_recv().unwrap() else { panic!("expected repeated search") };
        assert_eq!(repeated.role, ScopedSearchRole::Explicit);
        assert_ne!(explicit.generation, repeated.generation);
    }

    fn completion(pane: &SearchPaneV2, generation: u64, role: ScopedSearchRole, result: QueryResult) -> QueryResult {
        QueryResult::Any(Box::new(ScopedSearchCompletion {
            owner: pane.request_owner, generation, epoch: Arc::clone(&pane.request_epoch), role, result,
        }))
    }

    fn set_query(pane: &mut SearchPaneV2, query: &str) {
        if let Some(InputType::Textbox(input)) = pane.inputs.inputs.iter_mut().find(|input| {
            matches!(input, InputType::Textbox(textbox) if textbox.filter_key.is_some())
        }) {
            input.value = query.into();
        }
    }

    fn deliver(pane: &mut SearchPaneV2, navigator_route: bool, id: &'static str, result: QueryResult, ctx: &Ctx) {
        if navigator_route {
            NavigatorPane::on_query_finished(pane, id, result, ctx).unwrap();
        } else {
            Pane::on_query_finished(pane, id, result, true, ctx).unwrap();
        }
    }

    #[test]
    fn both_real_completion_routes_reject_aba_stale_and_accept_current_suggestion_and_search() {
        for navigator_route in [false, true] {
            let (ctx, rx, mut pane) = harness();

            // Same owner and text ensure only the obsolete revision rejects this completion.
            set_query(&mut pane, "same text");
            pane.autocomplete.set_query("same text".into());
            pane.autocomplete.update("same text".into(), vec!["keep".into()]);
            let (stale_revision, _) = pane.edit_query_at("same text".into(), 0);
            let (current_revision, _) = pane.edit_query_at("same text".into(), 1);
            set_query(&mut pane, "same text");
            pane.autocomplete.set_query("same text".into());
            let before = pane.autocomplete.suggestions.clone();
            let stale_suggestion = QueryResult::Any(Box::new(ScopedSearchCompletion {
                owner: pane.request_owner,
                generation: stale_revision,
                epoch: Arc::clone(&pane.request_epoch),
                role: ScopedSearchRole::Suggestion,
                result: QueryResult::SearchSuggestions(vec!["stale suggestion".into()]),
            }));
            deliver(&mut pane, navigator_route, SUGGESTIONS_ID, stale_suggestion, &ctx);
            assert_eq!(pane.autocomplete.suggestions, before);

            let current_suggestion = completion(&pane, current_revision, ScopedSearchRole::Suggestion,
                QueryResult::SearchSuggestions(vec!["current suggestion".into()]));
            deliver(&mut pane, navigator_route, SUGGESTIONS_ID, current_suggestion, &ctx);
            assert_eq!(pane.autocomplete.suggestions, ["current suggestion"]);
            assert!(pane.autocomplete.showing);

            // Use actual submitted request envelopes; repeated Enter advances revision with identical query text.
            set_query(&mut pane, "same text");
            pane.search(&ctx);
            let ClientRequest::ScopedSearch(stale_search) = rx.try_recv().unwrap() else { panic!("expected search") };
            pane.search(&ctx);
            let ClientRequest::ScopedSearch(current_search) = rx.try_recv().unwrap() else { panic!("expected repeated search") };
            let results = || {
                use crate::domain::{display::SearchKey, search::{PlayableItem, SearchItem, SearchSection, SearchResults, SongItem}};
                let mut results = SearchResults::default();
                results.add_section(SearchSection::new("songs", "Songs", vec![SearchItem::Playable(
                    PlayableItem::Song(SongItem {
                        video_id: "video".into(), title: "Expected item".into(), artist: "Artist".into(),
                        album: None, duration: None, thumbnail: None, explicit: false,
                        radio_playlist_id: None, search_key: SearchKey::default(),
                    }),
                )]));
                QueryResult::SearchResultSectioned(results)
            };
            let stale_search_result = QueryResult::Any(Box::new(ScopedSearchCompletion {
                owner: stale_search.owner,
                generation: stale_search.generation,
                epoch: stale_search.epoch,
                role: stale_search.role,
                result: results(),
            }));
            deliver(&mut pane, navigator_route, SEARCH_ID, stale_search_result, &ctx);
            assert_eq!(pane.phase, Phase::Search);
            assert_eq!(pane.view.stack_depth(), 1);

            let current_search_result = QueryResult::Any(Box::new(ScopedSearchCompletion {
                owner: current_search.owner,
                generation: current_search.generation,
                epoch: current_search.epoch,
                role: current_search.role,
                result: results(),
            }));
            deliver(&mut pane, navigator_route, SEARCH_ID, current_search_result, &ctx);
            assert_eq!(pane.phase, Phase::BrowseResults);
            let Some(SearchableContent::Results(results)) = pane.view.current().map(|level| &level.content) else {
                panic!("expected search results content");
            };
            assert!(results.title.contains("Results"));
            assert!(results.items.iter().any(|item| matches!(item, crate::domain::DetailItem::Song(song) if song.title() == "Expected item")));
        }
    }

    #[test]
    fn rapid_edits_coalesce_and_debounce_without_another_key_event() {
        let mut policy = AutocompleteDebounce::default();
        let (first_generation, first_scheduled) = policy.edit("dont".into(), 0);
        assert!(first_scheduled);
        assert_eq!(policy.take_due(first_generation, 149), None);

        let (latest_generation, latest_scheduled) = policy.edit("dont break".into(), 80);
        assert!(latest_scheduled);
        assert_eq!(policy.take_due(first_generation, 230), None);
        assert_eq!(policy.take_due(latest_generation, 229), None);
        assert_eq!(policy.take_due(latest_generation, 230).as_deref(), Some("dont break"));
        assert_eq!(policy.take_due(latest_generation, 400), None);
    }

    #[test]
    fn short_or_empty_edits_cancel_pending_suggestion_timer() {
        let mut policy = AutocompleteDebounce::default();
        let (old_generation, _) = policy.edit("query".into(), 0);
        let (new_generation, should_schedule) = policy.edit("".into(), 40);
        assert!(!should_schedule);
        assert_eq!(policy.take_due(old_generation, 500), None);
        assert_eq!(policy.take_due(new_generation, 500), None);
        let (short_generation, should_schedule) = policy.edit("a".into(), 600);
        assert!(!should_schedule);
        assert_eq!(policy.take_due(short_generation, 1000), None);
    }

    #[test]
    fn invalidation_and_aba_generations_reject_old_successes() {
        let owner = id::new();
        let mut policy = AutocompleteDebounce::default();
        let (first, _) = policy.edit("same query".into(), 0);
        let (aba, _) = policy.edit("different".into(), 10);
        let (latest, _) = policy.edit("same query".into(), 20);
        assert_ne!(first, latest);
        assert!(!scoped_completion_is_current(owner, first, first, owner, latest));
        assert!(!scoped_completion_is_current(owner, aba, aba, owner, latest));

        // Submit, clear, Escape, hide and reopen all invalidate by advancing
        // the same epoch; pane replacement changes the owner as well.
        for _ in 0..5 {
            let prior = policy.generation;
            let current = policy.invalidate();
            assert!(!scoped_completion_is_current(owner, prior, prior, owner, current));
        }
        let replacement = id::new();
        assert!(!scoped_completion_is_current(owner, policy.generation, policy.generation, replacement, policy.generation));
    }
}
