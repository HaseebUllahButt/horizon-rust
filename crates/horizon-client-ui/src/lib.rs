//! Client dialogs, screens, HUD overlays and narration independent of the game loop.
#![forbid(unsafe_code)]

#[cfg(test)]
use horizon_assets::resource_source;
use horizon_client_core::{bossbar, component, gamerules, lang, scoreboard, text};
use horizon_client_render::{
    bidi, font, hud, hud_layout, hud_overlays, tab_list, title_edition, ui, widgets,
};
use horizon_command as command;

pub mod boss_overlay;
pub mod confirm_screen;
pub mod dialog;
pub mod dialog_screen;
pub mod game_mode_switcher;
pub mod game_rules_screen;
pub mod gui_layers;
pub mod locator_bar;
pub mod screen_narrator;
pub mod spectator_menu;
pub mod win_screen;
