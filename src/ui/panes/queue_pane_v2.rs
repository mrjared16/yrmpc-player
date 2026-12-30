//! Queue Pane V2 - Uses ContentView for unified UI architecture
//!
//! This pane uses ContentView<QueueContent> for consistent layered architecture
//! with section headers ("Now Playing", "Up Next").
//!
//! ## Architecture
//!
//! ```text
//! QueuePaneV2
//!   └── ContentView<QueueContent>
//!         └── SectionList
//!               ├── "Now Playing" section (current song)
//!               └── "Up Next" section (remaining songs)
//! ```

use std::sync::Arc;

use anyhow::Result;
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    widgets::{Block, Borders},
};

use super::Pane;
use crate::{
    config::keys::{CommonAction, QueueActions},
    ctx::Ctx,
    domain::{ContentType, DetailItem, QueueContent, QueueItemOps, Song},
    shared::{
        events::AppEvent,
        key_event::KeyEvent,
        macros::{modal, status_info},
        mouse_event::MouseEvent,
    },
    ui::{
        UiAppEvent, UiEvent,
        modals::confirm_modal::{Action, ConfirmModal},
        panes::navigator_types::{
            ContentAction, DetailId, EntityRef, InputMode, MoveDirection, NavigatorPane,
            PaneAction, PaneId, TabId, TabPane,
        },
        widgets::{content_view::ContentView, list_item::ListItem},
    },
};

/// Render mode for the queue pane
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueRenderMode {
    /// Compact list only
    Compact,
    /// Selected track preview + queue list
    #[default]
    Player,
}

/// Queue Pane V2 - uses ContentView for unified architecture
#[derive(Debug, Default)]
pub struct QueuePaneV2 {
    /// ContentView handles all stack management and key handling
    view: ContentView<QueueContent>,
    /// Render mode (compact vs player)
    render_mode: QueueRenderMode,
    /// Full queue snapshot last pushed into `view` (semantic change detection)
    queue_snapshot: Arc<Vec<Song>>,
    /// Current song ID last pushed into `view`
    current_song_id: Option<u32>,
    /// Current song queue index last pushed into `view`
    current_index: Option<usize>,
}

impl QueuePaneV2 {
    pub fn new(_ctx: &Ctx) -> Self {
        Self {
            view: ContentView::new(),
            render_mode: QueueRenderMode::default(),
            queue_snapshot: Arc::default(),
            current_song_id: None,
            current_index: None,
        }
    }

    /// Toggle between Compact and Player render modes
    pub fn toggle_render_mode(&mut self) {
        self.render_mode = match self.render_mode {
            QueueRenderMode::Compact => QueueRenderMode::Player,
            QueueRenderMode::Player => QueueRenderMode::Compact,
        };
    }

    /// Sync ContentView with current queue state from Ctx.
    ///
    /// Rebuilds only when the semantic queue state (full queue snapshot,
    /// current song ID and index) actually changed, so selection, marks and
    /// find state survive unchanged renders and key presses. On a real
    /// rebuild, selection and marks are restored by queue song ID.
    fn sync_queue(&mut self, ctx: &Ctx) {
        let queue = ctx.queue_state().snapshot();
        let current = ctx.find_current_song_in_queue();
        let current_song_id = current.as_ref().and_then(|(_, song)| song.id);
        let current_index = current.as_ref().map(|(idx, _)| *idx);

        let queue_same =
            Arc::ptr_eq(&self.queue_snapshot, &queue) || *self.queue_snapshot == *queue;
        if queue_same
            && self.current_song_id == current_song_id
            && self.current_index == current_index
        {
            return;
        }

        let selected_id = self.selected_song_id();
        let marked_ids = self.marked_song_ids();

        self.view.clear();
        if !queue.is_empty() {
            self.view.push(QueueContent::new((*queue).clone(), current_index));
            self.restore_selection(selected_id);
            self.restore_marks(&marked_ids);
        }

        self.queue_snapshot = queue;
        self.current_song_id = current_song_id;
        self.current_index = current_index;
    }

    /// ID of the currently selected queue song (if any).
    fn selected_song_id(&self) -> Option<u32> {
        self.view
            .current()
            .and_then(|level| level.section_list.selected_item())
            .and_then(|item| item.as_song())
            .and_then(|song| song.id)
    }

    /// IDs of all marked queue songs.
    fn marked_song_ids(&self) -> Vec<u32> {
        self.view
            .current()
            .map(|level| {
                level
                    .section_list
                    .marked_items()
                    .into_iter()
                    .filter_map(|item| item.as_song())
                    .filter_map(|song| song.id)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Restore selection to the row of the song with `song_id`.
    fn restore_selection(&mut self, song_id: Option<u32>) {
        let Some(song_id) = song_id else {
            return;
        };
        let Some(level) = self.view.current_mut() else {
            return;
        };
        if let Some(idx) = Self::flat_row_for_id(level.section_list.items(), song_id) {
            level.section_list.list_view_mut().select(Some(idx));
        }
    }

    /// Restore marks for the songs with `ids`, mapped to their new rows.
    fn restore_marks(&mut self, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        let Some(level) = self.view.current_mut() else {
            return;
        };
        let rows: Vec<usize> = {
            let items = level.section_list.items();
            ids.iter().filter_map(|id| Self::flat_row_for_id(items, *id)).collect()
        };
        if rows.is_empty() {
            return;
        }
        let marks = level.section_list.list_view_mut().marked_mut();
        marks.clear();
        marks.extend(rows);
    }

    /// Flattened row whose song has `song_id`.
    fn flat_row_for_id(items: &[ListItem], song_id: u32) -> Option<usize> {
        items.iter().position(|item| item.as_song().and_then(|song| song.id) == Some(song_id))
    }

    /// Flattened row whose song matches `target` (ID first, URI fallback).
    fn flat_row_for_song(items: &[ListItem], target: &Song) -> Option<usize> {
        items
            .iter()
            .position(|item| item.as_song().is_some_and(|song| Self::same_song(song, target)))
    }

    /// Identify a song by ID when both sides have one, otherwise by URI.
    fn same_song(a: &Song, b: &Song) -> bool {
        match (a.id, b.id) {
            (Some(a), Some(b)) => a == b,
            _ => a.uri == b.uri,
        }
    }

    /// Jump selection to currently playing song's row.
    fn jump_to_current(&mut self, ctx: &Ctx) {
        let Some((_, current)) = ctx.find_current_song_in_queue() else {
            status_info!("No song is currently playing");
            return;
        };
        let Some(level) = self.view.current_mut() else {
            return;
        };
        match Self::flat_row_for_song(level.section_list.items(), &current) {
            Some(idx) => level.section_list.list_view_mut().select(Some(idx)),
            None => status_info!("Current song is not visible in the queue"),
        }
    }

    /// Get the currently selected song (if any), matching duplicates by ID.
    fn selected_song(&self, ctx: &Ctx) -> Option<Song> {
        let chosen = self.view.current()?.section_list.selected_item()?.as_song()?.clone();
        let queue = ctx.queue_state().read();
        queue.iter().find(|song| Self::same_song(song, &chosen)).cloned().or(Some(chosen))
    }

    /// Navigate to artist details for the selected queue item
    fn navigate_to_artist(&self, ctx: &Ctx) -> Option<EntityRef> {
        let song = self.selected_song(ctx)?;

        // Try to get artist browse ID from metadata
        if let Some(artist_id) = song.metadata.get("artist_browse_id").and_then(|v| v.first()) {
            let artist_name = song.artist().unwrap_or("Artist").to_string();
            Some(EntityRef {
                entity_type: DetailId::Artist,
                id: artist_id.clone(),
                name: artist_name,
            })
        } else {
            if let Some(artist_name) = song.artist() {
                log::warn!("No artist_browse_id for '{}', navigation not available", artist_name);
                status_info!("Artist navigation not available for this track");
            }
            None
        }
    }

    /// Interpret what activating a non-song detail item means in QueuePane.
    ///
    /// Song activation goes through [`Self::activate_item`] so queued songs
    /// play their existing queue entry by ID instead of replacing the queue.
    fn resolve_action(&self, item: DetailItem, ctx: &Ctx) -> PaneAction {
        match item {
            DetailItem::Song(song) => {
                if self.is_current_song(&song, ctx) {
                    PaneAction::TogglePause
                } else {
                    PaneAction::Play(song)
                }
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

    /// Whether `song` is the current track and playback is active.
    fn is_current_song(&self, song: &Song, ctx: &Ctx) -> bool {
        matches!(
            ctx.find_current_song_in_queue(),
            Some((_, current)) if Self::same_song(&current, song)
                && matches!(
                    ctx.status.state,
                    crate::domain::PlaybackState::Play | crate::domain::PlaybackState::Pause
                )
        )
    }

    /// Activate an item in the queue pane.
    ///
    /// Queue songs already belong to the queue: activation plays the existing
    /// entry by ID via `play_id` (keeping the queue intact) and toggles
    /// playback when the song is already current. Non-song items fall back to
    /// [`Self::resolve_action`].
    fn activate_item(&self, item: DetailItem, ctx: &Ctx) -> PaneAction {
        match self.resolve_action(item, ctx) {
            PaneAction::Play(song) => match song.id {
                Some(id) => {
                    ctx.queue_mutator().play_id(id);
                    PaneAction::Handled
                }
                None => PaneAction::Play(song),
            },
            action => action,
        }
    }

    /// Queue song IDs for the current selection.
    ///
    /// Marked songs take precedence. IDs come from the actual `DetailItem`
    /// songs in the list, so flattened "Now Playing"/"Up Next" headers and
    /// omitted pre-current songs cannot shift them onto the wrong queue row.
    fn selected_queue_ids(&self) -> Vec<u32> {
        let Some(level) = self.view.current() else {
            return Vec::new();
        };
        let items: Vec<&DetailItem> = if level.section_list.has_marked() {
            level.section_list.marked_items()
        } else {
            level.section_list.selected_item().into_iter().collect()
        };
        items.into_iter().filter_map(|item| item.as_song()).filter_map(|song| song.id).collect()
    }

    /// Handle queue-specific actions (delete all, shuffle, etc.)
    fn handle_queue_action(&mut self, action: QueueActions, ctx: &mut Ctx) -> Result<PaneAction> {
        match action {
            QueueActions::Play => {
                if let Some(level) = self.view.current() {
                    if let Some(item) = level.section_list.selected_item() {
                        return Ok(self.activate_item(item.clone(), ctx));
                    }
                }
                Ok(PaneAction::Handled)
            }
            QueueActions::Delete => {
                let ids = self.selected_queue_ids();
                if ids.is_empty() {
                    Ok(PaneAction::Handled)
                } else {
                    Ok(PaneAction::QueueDelete(ids))
                }
            }
            QueueActions::DeleteAll => {
                modal!(
                    ctx,
                    ConfirmModal::builder()
                        .ctx(ctx)
                        .message(vec![
                            "Are you sure you want to clear the queue?",
                            "This action cannot be undone."
                        ])
                        .action(Action::Single {
                            on_confirm: Box::new(|ctx| {
                                ctx.query().id("queue_clear_action").query(|client| {
                                    client.clear()?;
                                    let queue = client.playlist_info()?;
                                    Ok(crate::QueryResult::Queue(Some(queue)))
                                });
                                Ok(())
                            }),
                            confirm_label: Some("Clear"),
                            cancel_label: None,
                        })
                        .size((45, 6))
                        .build()
                );
                Ok(PaneAction::Handled)
            }
            QueueActions::JumpToCurrent => {
                self.jump_to_current(ctx);
                Ok(PaneAction::Handled)
            }
            QueueActions::Shuffle => {
                ctx.command(move |client| {
                    client.shuffle(None)?;
                    Ok(())
                });
                status_info!("Shuffled the queue");
                Ok(PaneAction::Handled)
            }
            _ => Ok(PaneAction::Handled),
        }
    }

    /// Render the selected track without changing the currently playing song.
    fn render_preview(&self, frame: &mut Frame, area: Rect, ctx: &Ctx) {
        use ratatui::{
            text::{Line, Span},
            widgets::{Paragraph, Wrap},
        };

        use crate::{
            domain::display::ListItemDisplay, shared::image_cache::ThumbnailSize,
            ui::widgets::async_image::AsyncImage,
        };

        let config = &ctx.config;

        let block = Block::default()
            .title(" Track preview ")
            .borders(Borders::ALL)
            .border_style(config.as_border_style());

        let inner = block.inner(area);
        frame.render_widget(block, area);

        let song = self
            .selected_song(ctx)
            .or_else(|| ctx.find_current_song_in_queue().map(|(_, song)| song));
        let Some(song) = song else {
            frame.render_widget(Paragraph::new("Select a track to preview it."), inner);
            return;
        };

        let [img_area, info_area] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(7)]).areas::<2>(inner);

        if let Some(url) = song.thumbnail_url().filter(|url| !url.is_empty()) {
            let image = AsyncImage::new(&ctx.image_cache, Some(url.to_string()))
                .size(ThumbnailSize::AlbumArt);
            frame.render_widget(image, img_area);
        } else {
            let placeholder = Block::default()
                .title(" No cover art ")
                .borders(Borders::ALL)
                .border_style(config.as_border_style());
            frame.render_widget(placeholder, img_area);
        }

        let mut lines =
            vec![Line::from(Span::styled(song.title(), config.theme.current_item_style))];
        if let Some(artist) = song.artist().filter(|value| !value.trim().is_empty()) {
            lines.push(Line::from(format!("Artist: {artist}")));
        }
        if let Some(album) = song.album().filter(|value| !value.trim().is_empty()) {
            lines.push(Line::from(format!("Album: {album}")));
        }
        if let Some(duration) = song.duration_text() {
            lines.push(Line::from(format!("Duration: {duration}")));
        }
        frame.render_widget(
            Paragraph::new(lines).style(config.as_text_style()).wrap(Wrap { trim: false }),
            info_area,
        );
    }

    fn render_list(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) {
        if self.view.has_content() {
            self.view.render(frame, area, ctx);
        } else {
            use ratatui::widgets::Paragraph;
            let block = Block::default()
                .title(" Queue (0) ")
                .borders(Borders::ALL)
                .border_style(ctx.config.as_border_style());
            frame.render_widget(Paragraph::new("Your queue is empty.").block(block), area);
        }
    }
}

// =============================================================================
// LEGACY PANE TRAIT IMPLEMENTATION
// =============================================================================

impl Pane for QueuePaneV2 {
    fn render(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) -> Result<()> {
        // Sync queue before rendering
        self.sync_queue(ctx);

        match self.render_mode {
            QueueRenderMode::Player if area.width >= 80 && area.height >= 12 => {
                // Split: 35% album art, 65% queue list
                let [art_area, list_area] =
                    Layout::horizontal([Constraint::Percentage(35), Constraint::Percentage(65)])
                        .areas::<2>(area);

                // Render the selected track preview.
                self.render_preview(frame, art_area, ctx);

                // Render queue list using ContentView
                self.render_list(frame, list_area, ctx);
            }
            _ => self.render_list(frame, area, ctx),
        }
        Ok(())
    }

    fn on_event(&mut self, event: &mut UiEvent, _is_visible: bool, ctx: &Ctx) -> Result<()> {
        if matches!(event, UiEvent::Player | UiEvent::QueueChanged) {
            self.sync_queue(ctx);
        }
        Ok(())
    }

    fn handle_action(&mut self, event: &mut KeyEvent, ctx: &mut Ctx) -> Result<()> {
        // Queue-specific actions first, unless the list is capturing text input
        if self.view.mode() == InputMode::Normal {
            if let Some(action) = event.as_queue_action(ctx) {
                let pane_action = self.handle_queue_action(action, ctx)?;
                match pane_action {
                    PaneAction::Handled => ctx.render()?,
                    PaneAction::Play(song) => {
                        if let Some(id) = song.id {
                            ctx.queue_mutator().play_id(id);
                        }
                    }
                    PaneAction::QueueDelete(ids) => {
                        ctx.queue_mutator().delete_ids(&ids);
                    }
                    _ => {}
                }
                return Ok(());
            }
        }

        // Delegate to ContentView
        let action = self.view.handle_key(event, ctx);
        match action {
            ContentAction::Handled => {
                // Handled internally by ContentView
            }
            ContentAction::Back => {
                // Back at root - no-op in queue pane
            }
            ContentAction::Mark(_) => {
                // Marks handled internally by SectionList
            }
            ContentAction::PlayScope(_) => {}
            ContentAction::Activate(item) => {
                // Queue songs play their existing queue entry by ID
                if let PaneAction::Play(song) = self.activate_item(item, ctx) {
                    if let Some(id) = song.id {
                        ctx.queue_mutator().play_id(id);
                    }
                }
            }
            ContentAction::Delete(items) => {
                let ids: Vec<u32> =
                    items.iter().filter_map(|i| i.as_song()).filter_map(|s| s.id).collect();
                if !ids.is_empty() {
                    ctx.queue_mutator().delete_ids(&ids);
                }
            }
            ContentAction::MoveUp(items) | ContentAction::MoveDown(items) => {
                // Queue move operations - would need queue IDs
                // For now, just render
            }
            ContentAction::Enqueue(_) => {
                // Items already in queue - enqueue is a no-op
            }
            ContentAction::Passthrough => {}
        }
        ctx.render()?;
        Ok(())
    }

    fn handle_mouse_event(&mut self, _event: MouseEvent, _ctx: &Ctx) -> Result<()> {
        Ok(())
    }
}

// =============================================================================
// NEW ARCHITECTURE: NavigatorPane + TabPane Implementation
// =============================================================================

impl NavigatorPane for QueuePaneV2 {
    fn id(&self) -> PaneId {
        PaneId::Tab(TabId::Queue)
    }

    fn mode(&self) -> InputMode {
        self.view.mode()
    }

    fn render(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) -> Result<()> {
        Pane::render(self, frame, area, ctx)
    }

    fn handle_key(&mut self, key: &mut KeyEvent, ctx: &mut Ctx) -> Result<PaneAction> {
        // Keep the view fresh without discarding selection, marks or find state
        self.sync_queue(ctx);

        // Find/Edit input routes to the list before queue shortcuts consume keys
        if self.view.mode() == InputMode::Normal {
            if let Some(action) = key.as_queue_action(ctx) {
                return self.handle_queue_action(action, ctx);
            }
        }

        // Delegate to ContentView
        let action = self.view.handle_key(key, ctx);

        match action {
            ContentAction::Handled => Ok(PaneAction::Handled),
            ContentAction::Back => {
                // Clear marks first if any
                if let Some(level) = self.view.current_mut() {
                    if level.section_list.has_marked() {
                        level.section_list.clear_marks();
                        return Ok(PaneAction::Handled);
                    }
                }
                Ok(PaneAction::BackPane)
            }
            ContentAction::Activate(item) => Ok(self.activate_item(item, ctx)),
            ContentAction::PlayScope(_) => Ok(PaneAction::Handled),
            ContentAction::Mark(_) => Ok(PaneAction::Handled),
            ContentAction::Delete(items) => {
                let ids: Vec<u32> =
                    items.iter().filter_map(|i| i.as_song()).filter_map(|s| s.id).collect();
                if !ids.is_empty() {
                    Ok(PaneAction::QueueDelete(ids))
                } else {
                    Ok(PaneAction::Handled)
                }
            }
            ContentAction::MoveUp(items) => {
                let ids: Vec<u32> =
                    items.iter().filter_map(|i| i.as_song()).filter_map(|s| s.id).collect();
                if !ids.is_empty() {
                    Ok(PaneAction::QueueMove { ids, direction: MoveDirection::Up })
                } else {
                    Ok(PaneAction::Handled)
                }
            }
            ContentAction::MoveDown(items) => {
                let ids: Vec<u32> =
                    items.iter().filter_map(|i| i.as_song()).filter_map(|s| s.id).collect();
                if !ids.is_empty() {
                    Ok(PaneAction::QueueMove { ids, direction: MoveDirection::Down })
                } else {
                    Ok(PaneAction::Handled)
                }
            }
            ContentAction::Enqueue(_) => {
                // Items already in queue - enqueue is a no-op
                Ok(PaneAction::Handled)
            }
            ContentAction::Passthrough => Ok(PaneAction::Handled),
        }
    }

    fn on_event(&mut self, event: &mut UiEvent, ctx: &Ctx) -> Result<()> {
        // Sync queue on player/queue events
        if matches!(event, UiEvent::Player | UiEvent::QueueChanged) {
            self.sync_queue(ctx);
        }
        Ok(())
    }
}

impl TabPane for QueuePaneV2 {
    fn tab_id(&self) -> TabId {
        TabId::Queue
    }

    fn current_stage(&self) -> &str {
        "List" // Queue has single stage
    }

    fn can_go_back_stage(&self) -> bool {
        false // No internal stages
    }

    fn go_back_stage(&mut self) -> bool {
        false // Nothing to go back to
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::{HashMap, HashSet},
        sync::{Arc, RwLock},
    };

    use crossbeam::channel::unbounded;

    use super::*;
    use crate::{
        backends::messaging::ClientRequest,
        config::Config,
        ctx::Ctx,
        domain::{PlaybackState, Song, Status},
        mpd::version::Version,
        shared::{
            image_cache::ImageCache, key_event::KeyEvent, ring_vec::RingVec,
        },
        ui::panes::navigator_types::NavigatorPane,
    };

    fn create_test_ctx() -> Ctx {
        create_test_ctx_with_client_rx().0
    }

    fn create_test_ctx_with_client_rx() -> (Ctx, crossbeam::channel::Receiver<ClientRequest>) {
        let (tx, _rx) = unbounded();
        let (work_tx, _work_rx) = unbounded();
        let (client_tx, client_rx) = unbounded();

        let ctx = Ctx {
            backend_version: Version::new(0, 0, 0),
            config: Arc::new(Config::default()),
            status: Status::default(),
            image_cache: ImageCache::new(tx.clone()),
            app_state: Arc::new(RwLock::new(crate::app_state::AppState::default())),
            controllers: crate::core::controllers::Controllers::new(
                vec![],
                tx.clone(),
                client_tx.clone(),
            ),
            stickers: HashMap::new(),
            active_tab: crate::config::tabs::TabName::from("Queue"),
            supported_commands: HashSet::new(),
            capabilities: &[],
            db_update_start: None,
            app_event_sender: tx.clone(),
            work_sender: work_tx,
            client_request_sender: client_tx.clone(),
            needs_render: Cell::new(false),
            stickers_to_fetch: RefCell::new(HashSet::new()),
            lrc_index: Default::default(),
            rendered_frames: 0,
            messages: RingVec::default(),
            last_status_update: std::time::Instant::now(),
            song_played: None,
            stickers_supported: crate::ctx::StickersSupport::Unsupported,
            scheduler: crate::core::scheduler::Scheduler::new((tx, client_tx)),
            debug_ui_log: None,
            queue_panel_visible: false,
            previous_tab: None,
        };
        (ctx, client_rx)
    }

    fn song(id: u32, uri: &str, title: &str) -> Song {
        Song {
            id: Some(id),
            uri: uri.to_string(),
            metadata: HashMap::from([("title".to_string(), vec![title.to_string()])]),
            ..Default::default()
        }
    }

    fn set_current(ctx: &mut Ctx, id: u32) {
        ctx.status.songid = Some(id);
        ctx.status.state = PlaybackState::Play;
    }

    fn selected_id(pane: &QueuePaneV2) -> Option<u32> {
        pane.view
            .current()
            .and_then(|level| level.section_list.selected_item())
            .and_then(|item| item.as_song())
            .and_then(|song| song.id)
    }

    #[test]
    fn queue_player_render_stays_inside_split_at_nonzero_origin() {
        use ratatui::{backend::TestBackend, Terminal};

        let ctx = create_test_ctx();
        ctx.queue_state().reconcile_from_backend(vec![song(1, "uri-1", "Distinctive title")]);
        let mut pane = QueuePaneV2::new(&ctx);
        let area = Rect::new(10, 2, 120, 12);
        let [art, list] = Layout::horizontal([
            Constraint::Percentage(35),
            Constraint::Percentage(65),
        ]).areas::<2>(area);
        let mut terminal = Terminal::new(TestBackend::new(140, 16)).unwrap();
        terminal.draw(|frame| Pane::render(&mut pane, frame, area, &ctx).unwrap()).unwrap();
        let buf = terminal.backend().buffer();
        let cells = |rect: Rect| -> String {
            (rect.y..rect.bottom())
                .flat_map(|y| (rect.x..rect.right()).map(move |x| buf[(x, y)].symbol()))
                .collect()
        };
        assert!(cells(list).contains("Distinctive title"), "queue title missing in list");
        assert!(cells(art).contains("Track preview"));
        assert!(!cells(list).contains("Track preview"));
        assert!(cells(Rect::new(0, 0, area.x, 16)).trim().is_empty());
        assert!(cells(Rect::new(area.right(), 0, 10, 16)).trim().is_empty());
        assert!(cells(Rect::new(area.x, 0, area.width, area.y)).trim().is_empty());
        assert!(cells(Rect::new(area.x, area.bottom(), area.width, 2)).trim().is_empty());
    }

    fn render_pane(pane: &mut QueuePaneV2, ctx: &Ctx, width: u16, height: u16) -> String {
        use ratatui::{backend::TestBackend, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let buf = terminal.draw(|frame| {
            let area = frame.area();
            NavigatorPane::render(pane, frame, area, ctx).unwrap();
        }).unwrap().buffer;
        (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn default_preview_follows_selected_queue_id_without_playback() {
        let (mut ctx, client_rx) = create_test_ctx_with_client_rx();
        let mut first = song(1, "duplicate", "First track");
        first.metadata.insert("artist".into(), vec!["First artist".into()]);
        let mut second = song(2, "duplicate", "Second track");
        second.metadata.insert("artist".into(), vec!["Second artist".into()]);
        second.metadata.insert("album".into(), vec!["Second album".into()]);
        second.duration = Some(std::time::Duration::from_secs(183));
        ctx.queue_state().reconcile_from_backend(vec![first, second]);
        set_current(&mut ctx, 1);
        let mut pane = QueuePaneV2::new(&ctx);

        let first_render = render_pane(&mut pane, &ctx, 120, 20);
        assert!(first_render.contains("Track preview"));
        assert!(first_render.contains("No cover art"));
        assert!(first_render.contains("Artist: First artist"));

        if selected_id(&pane).is_none() {
            let mut key: KeyEvent =
                crossterm::event::KeyEvent::new(KeyCode::Char('j'), crossterm::event::KeyModifiers::NONE)
                    .into();
            NavigatorPane::handle_key(&mut pane, &mut key, &mut ctx).unwrap();
        }
        assert_eq!(selected_id(&pane), Some(1));
        let mut key: KeyEvent =
            crossterm::event::KeyEvent::new(KeyCode::Char('j'), crossterm::event::KeyModifiers::NONE)
                .into();
        let action = NavigatorPane::handle_key(&mut pane, &mut key, &mut ctx).unwrap();
        assert!(matches!(action, PaneAction::Handled));
        assert_eq!(selected_id(&pane), Some(2));
        let second_render = render_pane(&mut pane, &ctx, 120, 20);
        assert!(second_render.contains("Artist: Second artist"));
        assert!(second_render.contains("Album: Second album"));
        assert!(second_render.contains("Duration: 3:03"));
        assert!(!second_render.contains("Artist: First artist"));
        assert!(client_rx.try_recv().is_err(), "preview must not issue playback requests");
        assert_eq!(ctx.status.songid, Some(1));

        pane.view.current_mut().unwrap().section_list.list_view_mut().select(None);
        let fallback = render_pane(&mut pane, &ctx, 120, 20);
        assert!(fallback.contains("Artist: First artist"));
    }

    #[test]
    fn preview_handles_narrow_empty_and_missing_metadata() {
        let ctx = create_test_ctx();
        let mut pane = QueuePaneV2::new(&ctx);
        let empty = render_pane(&mut pane, &ctx, 120, 20);
        assert!(empty.contains("Select a track to preview it."));
        assert!(empty.contains("Your queue is empty."));

        ctx.queue_state().reconcile_from_backend(vec![song(1, "uri", "Only title")]);
        let full = render_pane(&mut pane, &ctx, 120, 20);
        assert!(full.contains("No cover art"));
        assert!(full.contains("Only title"));
        assert!(!full.contains("Artist:"));
        assert!(!full.contains("Album:"));
        assert!(!full.contains("Duration:"));

        let narrow = render_pane(&mut pane, &ctx, 60, 20);
        assert!(!narrow.contains("Track preview"));
        assert!(narrow.contains("Only title"));
        let short = render_pane(&mut pane, &ctx, 120, 8);
        assert!(!short.contains("Track preview"));
        assert!(short.contains("Only title"));
    }

    #[test]
    fn resolve_action_toggles_pause_for_playing_song() {
        let mut ctx = create_test_ctx();
        let pane = QueuePaneV2::new(&ctx);

        let song = Song { id: Some(1), uri: "test_uri".to_string(), ..Default::default() };
        ctx.queue_state().reconcile_from_backend(vec![song.clone()]);
        ctx.status.songid = Some(1);
        ctx.status.state = PlaybackState::Play;

        let item = DetailItem::Song(song);
        let action = pane.resolve_action(item, &ctx);

        match action {
            PaneAction::TogglePause => {}
            PaneAction::Play(_) => panic!("Should toggle pause, not play"),
            _ => panic!("Unexpected action: {:?}", action),
        }
    }

    #[test]
    fn resolve_action_plays_different_song() {
        let mut ctx = create_test_ctx();
        let pane = QueuePaneV2::new(&ctx);

        let song1 = Song { id: Some(1), uri: "uri1".to_string(), ..Default::default() };
        let song2 = Song { id: Some(2), uri: "uri2".to_string(), ..Default::default() };
        ctx.queue_state().reconcile_from_backend(vec![song1.clone(), song2.clone()]);

        ctx.status.songid = Some(1);
        ctx.status.state = PlaybackState::Play;

        let item = DetailItem::Song(song2.clone());
        let action = pane.resolve_action(item, &ctx);

        match action {
            PaneAction::Play(s) => assert_eq!(s.id, song2.id),
            _ => panic!("Should play song2"),
        }
    }

    #[test]
    fn sync_queue_preserves_selection_marks_and_find_when_unchanged() {
        let ctx = create_test_ctx();
        ctx.queue_state().reconcile_from_backend(vec![
            song(1, "uri-1", "Alpha"),
            song(2, "uri-2", "Beta"),
            song(3, "uri-3", "Gamma"),
        ]);
        let mut pane = QueuePaneV2::new(&ctx);
        pane.sync_queue(&ctx);

        {
            let level = pane.view.current_mut().unwrap();
            level.section_list.list_view_mut().select(Some(2));
            level.section_list.toggle_mark();
            level.section_list.enter_find_mode("et");
        }

        let (selected_before, marks_before, display_before) = {
            let level = pane.view.current().unwrap();
            (
                level.section_list.selected(),
                level.section_list.marked_indices().collect::<Vec<_>>(),
                level.section_list.list_view().filter_display().unwrap(),
            )
        };
        assert!(selected_before.is_some());
        assert_eq!(marks_before, vec![2]);
        assert!(display_before.contains("/et"));

        // Unchanged sync (as happens on every render/key press) must not reset state.
        pane.sync_queue(&ctx);

        let level = pane.view.current().unwrap();
        assert_eq!(level.section_list.selected(), selected_before);
        assert_eq!(level.section_list.marked_indices().collect::<Vec<_>>(), marks_before);
        assert_eq!(level.section_list.mode(), InputMode::Find);
        assert_eq!(level.section_list.list_view().filter_display(), Some(display_before));
    }

    #[test]
    fn sync_queue_restores_selection_and_marks_by_id_after_change() {
        let ctx = create_test_ctx();
        ctx.queue_state().reconcile_from_backend(vec![
            song(1, "uri-1", "Alpha"),
            song(2, "uri-2", "Beta"),
            song(3, "uri-3", "Gamma"),
        ]);
        let mut pane = QueuePaneV2::new(&ctx);
        pane.sync_queue(&ctx);

        {
            let level = pane.view.current_mut().unwrap();
            level.section_list.list_view_mut().select(Some(2)); // Gamma (id 3)
            level.section_list.toggle_mark();
        }

        // Insert a song at the front; Gamma moves from row 2 to row 3.
        ctx.queue_state().reconcile_from_backend(vec![
            song(4, "uri-4", "Delta"),
            song(1, "uri-1", "Alpha"),
            song(2, "uri-2", "Beta"),
            song(3, "uri-3", "Gamma"),
        ]);
        pane.sync_queue(&ctx);

        let level = pane.view.current().unwrap();
        assert_eq!(selected_id(&pane), Some(3));
        assert_eq!(level.section_list.selected(), Some(3));
        assert_eq!(level.section_list.marked_indices().collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn delete_resolves_ids_from_songs_not_flattened_indices() {
        let mut ctx = create_test_ctx();
        ctx.queue_state().reconcile_from_backend(vec![
            song(1, "uri-1", "Alpha"),
            song(2, "uri-2", "Beta"),
            song(3, "uri-3", "Gamma"),
        ]);
        set_current(&mut ctx, 1);
        let mut pane = QueuePaneV2::new(&ctx);
        pane.sync_queue(&ctx);

        // Rows: header("Now Playing")=0, Alpha=1, header("Up Next")=2, Beta=3, Gamma=4.
        for (row, expected_id) in [(1usize, 1u32), (3, 2), (4, 3)] {
            pane.view.current_mut().unwrap().section_list.list_view_mut().select(Some(row));
            match pane.handle_queue_action(QueueActions::Delete, &mut ctx).unwrap() {
                PaneAction::QueueDelete(ids) => assert_eq!(ids, vec![expected_id]),
                other => panic!("row {row}: expected QueueDelete, got {:?}", other),
            }
        }
    }

    #[test]
    fn delete_and_selected_song_distinguish_duplicate_uris_by_id() {
        let mut ctx = create_test_ctx();
        ctx.queue_state().reconcile_from_backend(vec![
            song(1, "same-uri", "First"),
            song(2, "same-uri", "Second"),
        ]);
        let mut pane = QueuePaneV2::new(&ctx);
        pane.sync_queue(&ctx);

        pane.view.current_mut().unwrap().section_list.list_view_mut().select(Some(1));
        assert_eq!(pane.selected_song(&ctx).and_then(|s| s.id), Some(2));
        match pane.handle_queue_action(QueueActions::Delete, &mut ctx).unwrap() {
            PaneAction::QueueDelete(ids) => assert_eq!(ids, vec![2]),
            other => panic!("expected QueueDelete, got {:?}", other),
        }
    }

    #[test]
    fn jump_to_current_selects_flattened_row_of_current_song() {
        let mut ctx = create_test_ctx();
        ctx.queue_state().reconcile_from_backend(vec![
            song(1, "uri-1", "Alpha"),
            song(2, "uri-2", "Beta"),
            song(3, "uri-3", "Gamma"),
        ]);
        set_current(&mut ctx, 1);
        let mut pane = QueuePaneV2::new(&ctx);
        pane.sync_queue(&ctx);

        // Rows: header("Now Playing")=0, Alpha=1, header("Up Next")=2, Beta=3, Gamma=4.
        pane.view.current_mut().unwrap().section_list.list_view_mut().select(Some(4));
        pane.jump_to_current(&ctx);

        assert_eq!(selected_id(&pane), Some(1));
        assert_eq!(pane.view.current().unwrap().section_list.selected(), Some(1));
    }

    #[test]
    fn activation_plays_existing_queue_id_without_replacing_queue() {
        let (mut ctx, client_rx) = create_test_ctx_with_client_rx();
        ctx.queue_state().reconcile_from_backend(vec![
            song(1, "uri-1", "Alpha"),
            song(2, "uri-2", "Beta"),
        ]);
        set_current(&mut ctx, 1);
        let mut pane = QueuePaneV2::new(&ctx);
        pane.sync_queue(&ctx);

        // Rows: header("Now Playing")=0, Alpha=1, header("Up Next")=2, Beta=3.
        pane.view.current_mut().unwrap().section_list.list_view_mut().select(Some(3));
        let action = pane.handle_queue_action(QueueActions::Play, &mut ctx).unwrap();

        assert!(matches!(action, PaneAction::Handled), "got {:?}", action);
        assert_eq!(ctx.queue_state().len(), 2);
        let request = client_rx.try_recv().expect("play_id request should be dispatched");
        match request {
            ClientRequest::Query(query) => assert_eq!(query.id, "queue_play_id_action"),
            other => panic!("expected queue play_id query, got {:?}", other),
        }
    }

    #[test]
    fn activation_with_marks_still_plays_by_id_without_replacing_queue() {
        let (mut ctx, client_rx) = create_test_ctx_with_client_rx();
        ctx.queue_state().reconcile_from_backend(vec![
            song(1, "uri-1", "Alpha"),
            song(2, "uri-2", "Beta"),
        ]);
        set_current(&mut ctx, 1);
        let mut pane = QueuePaneV2::new(&ctx);
        pane.sync_queue(&ctx);

        {
            let level = pane.view.current_mut().unwrap();
            level.section_list.list_view_mut().select(Some(3));
            level.section_list.toggle_mark();
        }
        let action = pane.handle_queue_action(QueueActions::Play, &mut ctx).unwrap();

        assert!(matches!(action, PaneAction::Handled), "got {:?}", action);
        assert_eq!(ctx.queue_state().len(), 2);
        let request = client_rx.try_recv().expect("play_id request should be dispatched");
        match request {
            ClientRequest::Query(query) => assert_eq!(query.id, "queue_play_id_action"),
            other => panic!("expected queue play_id query, got {:?}", other),
        }
    }

    #[test]
    fn find_mode_input_routes_to_list_before_queue_shortcuts() {
        let mut ctx = create_test_ctx();
        ctx.queue_state().reconcile_from_backend(vec![song(1, "uri-1", "Alpha")]);
        let mut pane = QueuePaneV2::new(&ctx);
        pane.sync_queue(&ctx);
        pane.view.current_mut().unwrap().section_list.enter_find_mode("s");

        // 'a' is bound to QueueActions::AddToPlaylist in the default keymap.
        let mut key: KeyEvent =
            crossterm::event::KeyEvent::new(KeyCode::Char('a'), crossterm::event::KeyModifiers::NONE)
                .into();
        let action = NavigatorPane::handle_key(&mut pane, &mut key, &mut ctx).unwrap();

        assert!(matches!(action, PaneAction::Handled));
        let level = pane.view.current().unwrap();
        assert_eq!(level.section_list.mode(), InputMode::Find);
        assert!(level.section_list.list_view().filter_display().unwrap().contains("/sa"));
    }

    #[test]
    fn resolve_action_resumes_paused_song() {
        let mut ctx = create_test_ctx();
        let pane = QueuePaneV2::new(&ctx);

        let song = Song { id: Some(1), uri: "test_uri".to_string(), ..Default::default() };
        ctx.queue_state().reconcile_from_backend(vec![song.clone()]);
        ctx.status.songid = Some(1);
        ctx.status.state = PlaybackState::Pause;

        let item = DetailItem::Song(song);
        let action = pane.resolve_action(item, &ctx);

        match action {
            PaneAction::TogglePause => {}
            _ => panic!("Should toggle pause (resume), got: {:?}", action),
        }
    }
}
