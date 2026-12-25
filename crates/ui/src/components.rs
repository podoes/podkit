//! The design system's components: maud functions, plus class constants for the
//! elements that carry Datastar attributes (maud cannot forward arbitrary attributes
//! through a function). One file per component; the spec and the do's and don'ts are in
//! `docs/design/README.md`, and `/_ui` shows every one of them in every state.
//!
//! Rules for the files below, enforced by `build.rs`:
//!
//! - Class lists are whole string literals, in a `class` attribute or in a
//!   `const NAME: &str = ...;` item. Every class must be a utility encre-css knows or a
//!   `.ui-*` rule in `components.css`, or the build fails.
//! - So a `&str` const in this module tree is always a class list. Anything else (an
//!   asset path, an id prefix) is a `static`, or lives outside `components/`.
//! - No user data reaches `PreEscaped`; maud escapes every text and attribute value.
//!
//! Later cards add NEW files under `components/` instead of editing these.

mod audit_events;
mod avatar;
mod avatar_field;
mod badge;
mod banner;
mod bell;
mod breadcrumb;
mod button;
mod card;
mod chip;
mod coming_later;
mod dialog;
mod empty_state;
mod field;
mod icon;
mod image_logo;
mod kbd;
mod layout_kit;
mod log_viewer;
mod logo;
mod memory_bar;
mod menu;
mod metrics;
mod metrics_extra;
mod progress;
mod registry_select;
mod ring;
mod save_bar;
mod security_badge;
mod skeleton;
mod stepper;
mod table;
mod tabs;
mod team_mark;
mod terminal;
mod theme_toggle;
mod toast;
mod tooltip;
mod uptime_strip;
mod usage_meter;

pub use audit_events::{activity_card, audit_table, href as audit_event_href, when};
pub use avatar::{avatar, user_avatar, user_avatar_lg};
pub use avatar_field::{AvatarField, avatar_field};
#[allow(unused_imports)]
pub use badge::{Status, Tone, badge, state_mark, status_badge, status_dot, unchecked_mark};
#[allow(unused_imports)]
pub use banner::{BannerKind, banner, notice};
pub use bell::bell;
pub use breadcrumb::breadcrumb;
pub use button::{
	BUTTON, BUTTON_DANGER, BUTTON_OUTLINE, Size, Variant, button, button_class, icon_button,
	link_button,
};
pub use card::{
	card, card_content, card_description, card_footer, card_header, card_heading, card_section,
	card_title, link_card,
};
pub use chip::{chip, chip_group};
#[allow(unused_imports)]
pub use coming_later::{later_controls, later_empty, later_notice, later_table, soon_tag};
pub use dialog::{dialog, dialog_cancel, dialog_open_button, discard_confirm};
pub use empty_state::empty_state;
pub use field::{
	CHECKBOX, INPUT, LABEL, SELECT, SWITCH, TEXTAREA, checkbox_field, copy_field, error_text,
	help_text, invalid_text, password_field, reveal_button, select_field, switch_field, text_field,
	textarea_field,
};
pub use icon::{icon, icon_with};
pub use image_logo::{Priority, image_logo};
pub use kbd::{kbd, kbd_combo};
#[allow(unused_imports)]
pub use layout_kit::{
	Stat, code_block, filter_bar, grid_2, grid_3, grid_main, page_head, radio_card, radio_cards,
	row_menu, search_field, stat_strip,
};
pub use log_viewer::{log_viewer, log_viewer_titled};
pub use logo::{LogoSize, logo};
pub use memory_bar::memory_bar;
pub use menu::{MENU_ITEM, MENU_ITEM_DANGER, dropdown_menu, menu_label, menu_link, menu_separator};
#[allow(unused_imports)]
pub use metrics::{
	MetricsSection, REFRESH_SECONDS, metrics_body, metrics_section, range_phrase, range_value,
};
pub use metrics_extra::{Flavor, Ops, resource_monitoring};
pub use progress::progress;
pub use registry_select::{registry_choice, registry_select};
pub use ring::ring;
pub use save_bar::{save_bar, save_bar_in, saved as save_bar_saved, saved_in as save_bar_saved_in};
pub use security_badge::{act_now_marker, security_badge, severity_chip};
pub use skeleton::{skeleton, skeleton_row};
pub use stepper::{Current, stepper};
pub use table::table;
#[allow(unused_imports)]
pub use tabs::{RadioTab, TabItem, radio_tabs, tabs, tabs_with_soon};
pub use team_mark::{MarkSize, team_mark};
pub use terminal::{Terminal, terminal};
pub use theme_toggle::theme_toggle;
pub use toast::{toast, toast_region, toast_region_with};
pub use tooltip::tooltip;
pub use uptime_strip::{percent_text, uptime_strip};
pub use usage_meter::{MeterLevel, usage_meter};
