use crate::custom_event::{OpenType, RuffleEvent};
use crate::gui::dialogs::Dialogs;
use crate::gui::dialogs::message_dialog::MessageDialogConfiguration;
use crate::gui::{DebugMessage, DialogDescriptor, LocalizableText, text};
use crate::player::LaunchOptions;
use crate::preferences::GlobalPreferences;
use egui::{Button, Key, KeyboardShortcut, Modifiers, Widget};
use ruffle_core::config::Letterbox;
use ruffle_core::focus_tracker::DisplayObject;
use ruffle_core::player_state::PlayerStateArchive;
use ruffle_core::{Player, StageScaleMode};
use ruffle_frontend_utils::content::ContentDescriptor;
use ruffle_frontend_utils::recents::Recent;
use ruffle_render::quality::StageQuality;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use unic_langid::LanguageIdentifier;
use winit::event_loop::EventLoopProxy;

const PLAYER_STATE_SLOT_COUNT: u8 = 6;

pub struct MenuBar {
    event_loop: EventLoopProxy<RuffleEvent>,
    default_launch_options: LaunchOptions,
    preferences: GlobalPreferences,

    cached_recents: Option<Vec<Recent>>,
    pub currently_opened: Option<(ContentDescriptor, LaunchOptions)>,
    selected_state_slot: u8,
}

impl MenuBar {
    const SHORTCUT_FULLSCREEN: KeyboardShortcut = KeyboardShortcut::new(Modifiers::NONE, Key::F11);
    const SHORTCUT_FULLSCREEN_WINDOWS: KeyboardShortcut =
        KeyboardShortcut::new(Modifiers::ALT, Key::Enter);
    const SHORTCUT_OPEN: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::O);
    const SHORTCUT_OPEN_ADVANCED: KeyboardShortcut =
        KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::O);
    const SHORTCUT_SAVE_STATE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::S);
    const SHORTCUT_LOAD_STATE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::L);
    const SHORTCUT_PAUSE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::P);
    const SHORTCUT_STEP: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Space);
    const SHORTCUT_QUIT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Q);

    pub fn new(
        event_loop: EventLoopProxy<RuffleEvent>,
        default_launch_options: LaunchOptions,
        preferences: GlobalPreferences,
    ) -> Self {
        Self {
            event_loop,
            default_launch_options,
            cached_recents: None,
            currently_opened: None,
            selected_state_slot: 1,
            preferences,
        }
    }

    pub fn consume_shortcuts(
        &mut self,
        egui_ctx: &egui::Context,
        dialogs: &mut Dialogs,
        mut player: Option<&mut Player>,
    ) {
        // TODO(mike): Make some MenuItem struct with shortcut info to handle this more cleanly.
        if egui_ctx.input_mut(|input| input.consume_shortcut(&Self::SHORTCUT_OPEN_ADVANCED)) {
            dialogs.open_file_advanced();
        }
        if egui_ctx.input_mut(|input| input.consume_shortcut(&Self::SHORTCUT_OPEN)) {
            self.browse_and_open(OpenType::File);
        }
        if egui_ctx.input_mut(|input| input.consume_shortcut(&Self::SHORTCUT_QUIT)) {
            self.request_exit();
        }

        let save_state_pressed =
            egui_ctx.input_mut(|input| input.consume_shortcut(&Self::SHORTCUT_SAVE_STATE));
        let load_state_pressed =
            egui_ctx.input_mut(|input| input.consume_shortcut(&Self::SHORTCUT_LOAD_STATE));
        if let Some(player) = player.as_deref_mut() {
            if save_state_pressed {
                let result = match player.save_state_block_reason() {
                    Some(reason) => Err(reason.to_owned()),
                    None => root_swf_sha256(player).and_then(|swf_sha256| {
                        self.save_state(player, self.selected_state_slot, swf_sha256)
                    }),
                };
                if let Err(error) = result {
                    show_state_message(dialogs, "state-save-failure-title", error);
                }
            }
            if load_state_pressed {
                let result = root_swf_sha256(player).and_then(|swf_sha256| {
                    let slot = self.selected_state_slot;
                    let path = self.state_slot_path(&swf_sha256, slot);
                    if !path.is_file() {
                        return Err(format!("Slot {slot} is empty."));
                    }
                    self.load_state(slot, swf_sha256, path);
                    Ok(())
                });
                if let Err(error) = result {
                    show_state_message(dialogs, "state-load-failure-title", error);
                }
            }
        }

        if let Some(player) = &mut player {
            let playing = player.is_playing();
            if egui_ctx.input_mut(|input| input.consume_shortcut(&Self::SHORTCUT_PAUSE)) {
                player.set_is_playing(!playing);
            }
            if !playing && egui_ctx.input_mut(|input| input.consume_shortcut(&Self::SHORTCUT_STEP))
            {
                player.suspend_after_next_frame();
            }
        }

        let mut fullscreen_pressed =
            egui_ctx.input_mut(|input| input.consume_shortcut(&Self::SHORTCUT_FULLSCREEN));
        if cfg!(windows) && !fullscreen_pressed {
            // TODO We can remove this shortcut when we add some kind of preferences.
            fullscreen_pressed = egui_ctx
                .input_mut(|input| input.consume_shortcut(&Self::SHORTCUT_FULLSCREEN_WINDOWS));
        }
        if let Some(player) = &mut player
            && fullscreen_pressed
        {
            let is_fullscreen = player.is_fullscreen();
            player.set_fullscreen(!is_fullscreen);
        }
    }

    pub fn show(
        &mut self,
        locale: &LanguageIdentifier,
        egui_ui: &mut egui::Ui,
        dialogs: &mut Dialogs,
        mut player: Option<&mut Player>,
    ) {
        egui::Panel::top("menu_bar").show(egui_ui, |ui| {
             egui::MenuBar::new().ui(ui, |ui| {
                self.file_menu(locale, ui, dialogs, &mut player);
                self.view_menu(locale, ui, &mut player);
                self.controls_menu(locale, ui, dialogs, &mut player);
                ui.menu_button( text(locale, "bookmarks-menu"), |ui| {
                    if Button::new(text(locale, "bookmarks-menu-add")).ui(ui).clicked() {
                        ui.close();

                        let content_descriptor = self.currently_opened.as_ref().map(|(desc, _)| desc.clone());
                        dialogs.open_add_bookmark(content_descriptor);
                    }

                    if Button::new(text(locale, "bookmarks-menu-manage")).ui(ui).clicked() {
                        ui.close();
                        dialogs.open_bookmarks();
                    }

                    if self.preferences.have_bookmarks() {
                        ui.separator();
                        self.preferences.bookmarks(|bookmarks| {
                            for bookmark in bookmarks.iter().filter(|x| !x.is_invalid()) {
                                if Button::new(&bookmark.name).ui(ui).clicked() {
                                    ui.close();
                                    let mut options = self.default_launch_options.clone();
                                    options.custom_title = Some(bookmark.name.clone());
                                    let _ = self.event_loop.send_event(RuffleEvent::Open(
                                        bookmark.content_descriptor.clone(),
                                        Box::new(options),
                                    ));
                                }
                            }
                        });
                    }
                });
                ui.menu_button(text(locale, "debug-menu"), |ui| {
                    ui.add_enabled_ui(player.is_some(), |ui| {
                        if Button::new(text(locale, "debug-menu-open-stage")).ui(ui).clicked() {
                            ui.close();
                            if let Some(player) = &mut player {
                                player.debug_ui().queue_message(DebugMessage::TrackStage);
                            }
                        }
                        if let Some(player) = &mut player {
                            let mut has_root_movie_clip = false;
                            player.mutate_with_update_context(|ctx| {
                                has_root_movie_clip = matches!(ctx.stage.root_clip(), Some(DisplayObject::MovieClip(_)));
                            });
                            let button = Button::new(text(locale, "debug-menu-open-root-movie-clip"));
                            if ui.add_enabled(has_root_movie_clip, button).clicked() {
                                ui.close();
                                player.debug_ui().queue_message(DebugMessage::TrackRootMovieClip);
                            }
                        }
                        ui.separator();
                        if Button::new(text(locale, "debug-menu-open-movie")).ui(ui).clicked() {
                            ui.close();
                            if let Some(player) = &mut player {
                                player.debug_ui().queue_message(DebugMessage::TrackTopLevelMovie);
                            }
                        }
                        if Button::new(text(locale, "debug-menu-open-movie-list")).ui(ui).clicked() {
                            ui.close();
                            if let Some(player) = &mut player {
                                player.debug_ui().queue_message(DebugMessage::ShowKnownMovies);
                            }
                        }
                        if Button::new(text(locale, "debug-menu-open-domain-list")).ui(ui).clicked() {
                            ui.close();
                            if let Some(player) = &mut player {
                                player.debug_ui().queue_message(DebugMessage::ShowDomains);
                            }
                        }
                        ui.separator();
                        if Button::new(text(locale, "debug-menu-search-display-objects")).ui(ui).clicked() {
                            ui.close();
                            if let Some(player) = &mut player {
                                player.debug_ui().queue_message(DebugMessage::SearchForDisplayObject);
                            }
                        }
                    });
                });
                ui.menu_button(text(locale, "help-menu"), |ui| {
                    if ui.button(text(locale, "help-menu-join-discord")).clicked() {
                        self.launch_website(ui, "https://discord.gg/ruffle");
                    }
                    if ui.button(text(locale, "help-menu-report-a-bug")).clicked() {
                        self.launch_website(ui, "https://github.com/ruffle-rs/ruffle/issues/new?assignees=&labels=bug&projects=&template=bug_report.yml");
                    }
                    if ui.button(text(locale, "help-menu-sponsor-development")).clicked() {
                        self.launch_website(ui, "https://opencollective.com/ruffle/");
                    }
                    if ui.button(text(locale, "help-menu-translate-ruffle")).clicked() {
                        self.launch_website(ui, "https://crowdin.com/project/ruffle");
                    }
                    ui.separator();
                    if ui.button(text(locale, "help-menu-about")).clicked() {
                        dialogs.open_about_screen();
                        ui.close();
                    }
                });
            });
        });
    }

    fn file_menu(
        &mut self,
        locale: &LanguageIdentifier,
        ui: &mut egui::Ui,
        dialogs: &mut Dialogs,
        player: &mut Option<&mut Player>,
    ) {
        let player_exists = player.is_some();
        ui.menu_button(text(locale, "file-menu"), |ui| {
            if Button::new(text(locale, "file-menu-open-file"))
                .shortcut_text(ui.ctx().format_shortcut(&Self::SHORTCUT_OPEN))
                .ui(ui)
                .clicked()
            {
                ui.close();
                self.browse_and_open(OpenType::File);
            }

            if Button::new(text(locale, "file-menu-open-directory"))
                .ui(ui)
                .clicked()
            {
                ui.close();
                self.browse_and_open(OpenType::Directory);
            }

            if Button::new(text(locale, "file-menu-open-advanced"))
                .shortcut_text(ui.ctx().format_shortcut(&Self::SHORTCUT_OPEN_ADVANCED))
                .ui(ui)
                .clicked()
            {
                ui.close();
                dialogs.open_file_advanced();
            }
            ui.separator();

            if ui
                .add_enabled(player_exists, Button::new(text(locale, "file-menu-reload")))
                .clicked()
            {
                self.reload_movie(ui);
            }

            if ui
                .add_enabled(player_exists, Button::new(text(locale, "file-menu-close")))
                .clicked()
            {
                self.close_movie(ui);
            }
            ui.separator();

            ui.add_enabled_ui(player_exists, |ui| {
                let swf_sha256 = player.as_deref_mut().and_then(|player| {
                    root_swf_sha256(player)
                        .inspect_err(|error| {
                            tracing::debug!("Save-state menu unavailable: {error}")
                        })
                        .ok()
                });
                let save_state_block_reason = player
                    .as_deref_mut()
                    .and_then(Player::save_state_block_reason);
                let save_state_enabled = swf_sha256.is_some() && save_state_block_reason.is_none();

                let save_state_response = ui.add_enabled_ui(save_state_enabled, |ui| {
                    ui.menu_button(text(locale, "file-menu-save-state"), |ui| {
                        for slot in 1..=PLAYER_STATE_SLOT_COUNT {
                            let label = state_slot_label(locale, self.selected_state_slot, slot);
                            if ui.button(label).clicked() {
                                ui.close();
                                self.selected_state_slot = slot;
                                let result = match (swf_sha256.as_ref(), player.as_deref_mut()) {
                                    (Some(swf_sha256), Some(player)) => {
                                        self.save_state(player, slot, swf_sha256.clone())
                                    }
                                    _ => {
                                        Err("The root movie is not ready for a save state.".into())
                                    }
                                };
                                if let Err(error) = result {
                                    show_state_message(dialogs, "state-save-failure-title", error);
                                }
                            }
                        }
                    })
                });
                if let Some(reason) = save_state_block_reason {
                    save_state_response.response.on_hover_text(reason);
                }

                ui.menu_button(text(locale, "file-menu-load-state"), |ui| {
                    for slot in 1..=PLAYER_STATE_SLOT_COUNT {
                        let label = state_slot_label(locale, self.selected_state_slot, slot);
                        let path = swf_sha256
                            .as_ref()
                            .map(|swf_sha256| self.state_slot_path(swf_sha256, slot));
                        let enabled = path.as_ref().is_some_and(|path| path.is_file());
                        if ui.add_enabled(enabled, Button::new(label)).clicked() {
                            ui.close();
                            self.selected_state_slot = slot;
                            if let (Some(swf_sha256), Some(path)) = (swf_sha256.clone(), path) {
                                self.load_state(slot, swf_sha256, path);
                            }
                        }
                    }
                });
            });

            ui.separator();

            let recent_menu_response = ui
                .menu_button(text(locale, "file-menu-recents"), |ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                    ui.set_min_width(250.0);

                    if self
                        .cached_recents
                        .as_ref()
                        .map(|x| x.is_empty())
                        .unwrap_or(true)
                    {
                        ui.label(text(locale, "file-menu-recents-empty"));
                    }

                    if let Some(recents) = &self.cached_recents {
                        for recent in recents {
                            if ui.button(&recent.name).clicked() {
                                ui.close();
                                let _ = self.event_loop.send_event(RuffleEvent::Open(
                                    recent.content_descriptor.clone(),
                                    Box::new(self.default_launch_options.clone()),
                                ));
                            }
                        }
                    };
                })
                .inner;

            match recent_menu_response {
                // recreate the cache on the first draw.
                Some(_) if self.cached_recents.is_none() => {
                    self.cached_recents = Some(self.preferences.recents(|recents| {
                        recents
                            .iter()
                            .rev()
                            .filter(|x| !x.is_invalid() && x.is_available())
                            .cloned()
                            .collect::<Vec<_>>()
                    }))
                }
                // clear cache, since menu was closed.
                None if self.cached_recents.is_some() => self.cached_recents = None,
                _ => {}
            }
            ui.separator();

            if ui
                .add_enabled(player_exists, Button::new(text(locale, "file-menu-export")))
                .clicked()
            {
                self.export_bundle(ui);
            }
            ui.separator();

            if Button::new(text(locale, "file-menu-preferences"))
                .ui(ui)
                .clicked()
            {
                ui.close();
                dialogs.open_preferences();
            }
            ui.separator();

            if Button::new(text(locale, "file-menu-exit"))
                .shortcut_text(ui.ctx().format_shortcut(&Self::SHORTCUT_QUIT))
                .ui(ui)
                .clicked()
            {
                ui.close();
                self.request_exit();
            }
        });
    }

    fn view_menu(
        &self,
        locale: &LanguageIdentifier,
        ui: &mut egui::Ui,
        player: &mut Option<&mut Player>,
    ) {
        ui.menu_button(text(locale, "view-menu"), |ui| {
            ui.add_enabled_ui(player.is_some(), |ui| {
                ui.menu_button(text(locale, "scale-mode"), |ui| {
                    let items = [
                        (
                            "scale-mode-noscale",
                            "scale-mode-noscale-tooltip",
                            StageScaleMode::NoScale,
                        ),
                        (
                            "scale-mode-showall",
                            "scale-mode-showall-tooltip",
                            StageScaleMode::ShowAll,
                        ),
                        (
                            "scale-mode-exactfit",
                            "scale-mode-exactfit-tooltip",
                            StageScaleMode::ExactFit,
                        ),
                        (
                            "scale-mode-noborder",
                            "scale-mode-noborder-tooltip",
                            StageScaleMode::NoBorder,
                        ),
                    ];
                    let current_scale_mode = player.as_mut().map(|player| player.scale_mode());
                    for (id, tooltip_id, scale_mode) in items {
                        let response = if Some(scale_mode) == current_scale_mode {
                            ui.checkbox(&mut true, text(locale, id))
                        } else {
                            ui.button(text(locale, id))
                        }
                        .on_hover_text_at_pointer(text(locale, tooltip_id));
                        if response.clicked() {
                            ui.close();
                            if let Some(player) = player {
                                player.set_scale_mode(scale_mode);
                            }
                        }
                    }
                    ui.separator();

                    let original_forced_scale_mode = player
                        .as_mut()
                        .is_some_and(|player| player.forced_scale_mode());
                    let mut forced_scale_mode = original_forced_scale_mode;
                    ui.checkbox(&mut forced_scale_mode, text(locale, "scale-mode-force"))
                        .on_hover_text_at_pointer(text(locale, "scale-mode-force-tooltip"));
                    if let Some(player) = player
                        && forced_scale_mode != original_forced_scale_mode
                    {
                        player.set_forced_scale_mode(forced_scale_mode);
                    }
                });

                let original_letterbox = if let Some(player) = player {
                    player.letterbox() == Letterbox::On
                } else {
                    false
                };
                let mut letterbox = original_letterbox;
                ui.checkbox(&mut letterbox, text(locale, "letterbox"));
                if let Some(player) = player
                    && letterbox != original_letterbox
                {
                    player.set_letterbox(if letterbox {
                        Letterbox::On
                    } else {
                        Letterbox::Off
                    });
                }
                ui.separator();

                if Button::new(text(locale, "view-menu-fullscreen"))
                    .shortcut_text(ui.ctx().format_shortcut(&Self::SHORTCUT_FULLSCREEN))
                    .ui(ui)
                    .clicked()
                {
                    ui.close();
                    if let Some(player) = player {
                        player.set_fullscreen(true);
                    }
                }
                ui.separator();

                ui.menu_button(text(locale, "quality"), |ui| {
                    let items = [
                        ("quality-low", StageQuality::Low),
                        ("quality-medium", StageQuality::Medium),
                        ("quality-high", StageQuality::High),
                        ("quality-best", StageQuality::Best),
                        ("quality-high8x8", StageQuality::High8x8),
                        ("quality-high8x8linear", StageQuality::High8x8Linear),
                        ("quality-high16x16", StageQuality::High16x16),
                        ("quality-high16x16linear", StageQuality::High16x16Linear),
                    ];
                    let current_quality = player.as_mut().map(|player| player.quality());
                    for (id, quality) in items {
                        let clicked = if Some(quality) == current_quality {
                            ui.checkbox(&mut true, text(locale, id)).clicked()
                        } else {
                            ui.button(text(locale, id)).clicked()
                        };
                        if clicked {
                            ui.close();
                            if let Some(player) = player {
                                player.set_quality(quality);
                            }
                        }
                    }
                });
            });
        });
    }

    fn controls_menu(
        &self,
        locale: &LanguageIdentifier,
        ui: &mut egui::Ui,
        dialogs: &mut Dialogs,
        player: &mut Option<&mut Player>,
    ) {
        ui.menu_button(text(locale, "controls-menu"), |ui| {
            ui.add_enabled_ui(player.is_some(), |ui| {
                let playing = player.as_ref().is_some_and(|p| p.is_playing());
                let btn_name = if playing {
                    "controls-menu-suspend"
                } else {
                    "controls-menu-resume"
                };
                if Button::new(text(locale, btn_name))
                    .shortcut_text(ui.ctx().format_shortcut(&Self::SHORTCUT_PAUSE))
                    .ui(ui)
                    .clicked()
                {
                    ui.close();
                    if let Some(player) = player {
                        player.set_is_playing(!playing);
                    }
                }

                ui.add_enabled_ui(!playing, |ui| {
                    if Button::new(text(locale, "controls-menu-step-once"))
                        .shortcut_text(ui.ctx().format_shortcut(&Self::SHORTCUT_STEP))
                        .ui(ui)
                        .clicked()
                    {
                        ui.close();
                        if let Some(player) = player {
                            player.suspend_after_next_frame();
                        }
                    }
                });
            });
            if Button::new(text(locale, "controls-menu-volume"))
                .ui(ui)
                .clicked()
            {
                dialogs.open_volume_controls();
                ui.close();
            }
        });
    }

    fn browse_and_open(&self, open_type: OpenType) {
        let _ = self.event_loop.send_event(RuffleEvent::BrowseAndOpen(
            Box::new(self.default_launch_options.clone()),
            open_type,
        ));
    }

    fn close_movie(&mut self, ui: &egui::Ui) {
        let _ = self.event_loop.send_event(RuffleEvent::CloseFile);
        self.currently_opened = None;
        ui.close();
    }

    fn reload_movie(&mut self, ui: &egui::Ui) {
        let _ = self.event_loop.send_event(RuffleEvent::CloseFile);
        if let Some((movie_url, opts)) = self.currently_opened.take() {
            let _ = self
                .event_loop
                .send_event(RuffleEvent::Open(movie_url, opts.into()));
        }
        ui.close();
    }

    fn request_exit(&self) {
        let _ = self.event_loop.send_event(RuffleEvent::ExitRequested);
    }

    fn launch_website(&self, ui: &egui::Ui, url: &str) {
        let _ = webbrowser::open(url);
        ui.close();
    }

    fn export_bundle(&self, ui: &egui::Ui) {
        let _ = self.event_loop.send_event(RuffleEvent::ExportBundle);
        ui.close();
    }

    fn state_slot_path(&self, swf_sha256: &str, slot: u8) -> PathBuf {
        let save_directory = self
            .currently_opened
            .as_ref()
            .map(|(_, options)| &options.save_directory)
            .unwrap_or(&self.default_launch_options.save_directory);
        save_directory
            .join("player-states")
            .join(swf_sha256)
            .join(format!("slot-{slot}.json"))
    }

    fn save_state(&self, player: &mut Player, slot: u8, swf_sha256: String) -> Result<(), String> {
        if let Some(reason) = player.save_state_block_reason() {
            return Err(reason.to_owned());
        }
        let was_playing = player.is_playing();
        player.set_is_playing(false);
        let archive = player.snapshot_runtime_archive(&swf_sha256);
        player.set_is_playing(was_playing);
        let archive = archive.map_err(|error| error.to_string())?;
        let path = self.state_slot_path(&swf_sha256, slot);
        let event_loop = self.event_loop.clone();

        tokio::task::spawn_blocking(move || {
            let result = archive
                .to_json()
                .map_err(|error| error.to_string())
                .and_then(|bytes| {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                    }
                    fs::write(&path, bytes).map_err(|error| error.to_string())
                });
            let _ = event_loop.send_event(RuffleEvent::StateSaveCompleted { slot, result });
        });
        Ok(())
    }

    fn load_state(&self, slot: u8, swf_sha256: String, path: PathBuf) {
        let event_loop = self.event_loop.clone();
        tokio::task::spawn_blocking(move || {
            let result = fs::read(path)
                .map_err(|error| error.to_string())
                .and_then(|bytes| {
                    PlayerStateArchive::from_json(&bytes).map_err(|error| error.to_string())
                });
            let _ = event_loop.send_event(RuffleEvent::StateArchiveLoaded {
                slot,
                swf_sha256,
                result,
            });
        });
    }
}

fn root_swf_sha256(player: &mut Player) -> Result<String, String> {
    let mut result = None;
    player.mutate_with_update_context(|context| {
        if !context.root_swf.is_movie() {
            result = Some(Err("The root movie has not loaded yet.".to_owned()));
            return;
        }
        result = Some(
            context
                .root_swf
                .snapshot()
                .map(|snapshot| {
                    Sha256::digest(snapshot.swf_bytes())
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect()
                })
                .map_err(|error| error.to_string()),
        );
    });
    result.unwrap_or_else(|| Err("There is no active root movie.".to_owned()))
}

fn show_state_message(dialogs: &mut Dialogs, title: &'static str, message: String) {
    dialogs.open_dialog(DialogDescriptor::ShowMessage(
        MessageDialogConfiguration::new(
            LocalizableText::LocalizedText(title),
            LocalizableText::NonLocalizedText(message.into()),
        ),
    ));
}

fn state_slot_label(locale: &LanguageIdentifier, selected_slot: u8, slot: u8) -> String {
    let selected_marker = if selected_slot == slot {
        format!(" ({})", text(locale, "file-menu-state-slot-selected"))
    } else {
        String::new()
    };
    format!(
        "{} {slot}{selected_marker}",
        text(locale, "file-menu-state-slot")
    )
}
