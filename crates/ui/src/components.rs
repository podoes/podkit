//! What podkit's pages share beyond chadcn's components: maud functions, one file each, that
//! carry a rule of podkit's own. The spec is in `docs/design/README.md`.
//!
//! Rules for the files below, enforced by `build.rs`:
//!
//! - Class lists are whole string literals, in a `class` attribute or in a
//!   `const NAME: &str = ...;` item. Every class must be a utility encre-css knows or a
//!   `.ui-*` rule in `components.css`, or the build fails.
//! - So a `&str` const in this module tree is always a class list. Anything else (an
//!   asset path, an id prefix) is a `static`, or lives outside `components/`.
//! - No user data reaches `PreEscaped`; maud escapes every text and attribute value.

mod audit_events;
mod avatar;
mod avatar_field;
mod badge;
mod banner;
mod bell;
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
mod toast;
mod uptime_strip;
mod usage_meter;

pub(crate) use audit_events::{AUDIT_COLUMNS, audit_cells};
pub use audit_events::{activity_card, audit_table, href as audit_event_href};
pub use avatar::{user_avatar, user_avatar_lg};
pub use avatar_field::{AvatarField, avatar_field};
pub use badge::{Status, Tone, badge, keyed_mark, state_mark, status_badge, unchecked_mark};
pub use banner::{BannerKind, banner, notice};
pub use bell::bell;
pub use chip::{chip, chip_group};
pub use coming_later::{later_controls, later_empty, later_notice, later_table, soon_tag};
pub use dialog::{Confirm, closer, dialog};
pub use empty_state::empty_state;
pub use field::{copy_field, signal_error};
pub use icon::{glyph, icon};
pub use image_logo::{Priority, image_logo};
pub use kbd::kbd;
pub use layout_kit::{
	Stat, code_block, facts, grid_2, grid_main, mark_link, page_head, page_head_parts, radio_card,
	radio_cards, row_menu, search_field, stat_strip,
};
pub use log_viewer::{log_viewer, log_viewer_titled};
pub use logo::{LogoSize, logo};
pub use memory_bar::memory_bar;
pub use menu::{dropdown_menu, menu_label, menu_link, menu_separator};
#[cfg(test)]
pub use metrics::range_value;
pub use metrics::{MetricsSection, RangeQuery, metrics_body, metrics_section, now, range_phrase};
pub use metrics_extra::{Flavor, Ops, resource_monitoring};
pub use progress::progress;
pub use registry_select::{registry_choice, registry_select};
pub use ring::ring;
pub use save_bar::{save_bar, save_bar_in, saved as save_bar_saved};
pub use security_badge::{act_now_marker, security_badge, severity_chip};
pub use skeleton::skeleton_row;
pub use stepper::{Current, stepper};
pub use table::table;
pub use tabs::{TabItem, tabs, tabs_with_soon};
pub use team_mark::{MarkSize, team_mark};
pub use terminal::{Terminal, terminal};
pub use toast::{toast, toast_region, toast_region_with};
pub use uptime_strip::{percent_text, uptime_strip};
pub use usage_meter::{MeterLevel, usage_meter};
