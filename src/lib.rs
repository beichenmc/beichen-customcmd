#![forbid(unsafe_code)]
//! customcmd — Independent Rust/WASM custom chest-menu plugin (`/menu`) for BeichenMC.
//!
//! `/menu` (players only) opens a `rows * 9` chest GUI from a line-based
//! config persisted in the per-plugin KV under the key `menu`. When the key
//! is missing or unparseable, the built-in `DEFAULT_MENU` below is used.
//!
//! Config format: one directive per `\n`-separated line, unknown lines
//! ignored, item fields `;`-separated:
//!
//! ```text
//! title=<legacy &-formatted title>
//! rows=<1..6>
//! item=<slot>;<item-id>;<count>;<name>;<lore>;<command>
//! ```
//!
//! `lore` may be empty; an empty `name` leaves the vanilla item name. The
//! item `command` runs as the server console with `%player%` substituted by
//! the clicker's name: a command that is exactly `%close%` only closes the
//! menu, and a `%stayopen%` prefix runs the command and keeps the menu open.
//! Clicking a menu icon never picks it up.
//!
//! Uses `beichenmc:gui-context@0.1.0` for collision-free overlapping GUI identity
//! and dynamically mutes `GuiClick`/`MenuClose` listeners when 0 menus are open.

use std::collections::HashSet;

use beichen_plugin_bindings::Guest;
use beichen_plugin_bindings::bindings;
use beichen_plugin_bindings::bindings::beichenmc::plugin::commands::{CommandSender, SenderKind};
use beichen_plugin_bindings::bindings::beichenmc::plugin::events::{
    self, Event, EventKind, GuiClickResult, GuiKind,
};
use beichen_plugin_bindings::bindings::beichenmc::plugin::types::{ChatTarget, GuiItem, Priority};
use beichen_plugin_bindings::bindings::beichenmc::plugin::{
    gui, inventory, log, player, server, storage,
};
use beichen_plugin_bindings::bindings::gui_context;
use beichen_plugin_fmt::legacy_to_json;
use parking_lot::Mutex;

/// Per-plugin KV key holding the config text.
const MENU_KEY: &str = "menu";

/// Built-in fallback menu used when no custom menu is stored in plugin KV.
/// Uses safe `%close%` actions so unconfigured fallback icons never execute
/// privileged console commands.
const DEFAULT_MENU: &str = "\
title=&cBeichen &7Menú
rows=3
item=11;minecraft:nether_star;1;&c✦ &fBeichenMC &c✦;&7Menú principal del servidor;%close%
item=13;minecraft:writable_book;1;&eGuía rápida;&7Usa &f/help &7para ver los comandos;%close%
item=15;minecraft:emerald;1;&aServidor activo;&7Todo listo para jugar;%close%
item=26;minecraft:barrier;1;&cCerrar;&7Cierra este menú;%close%";

/// `/menu` and click permission gate (`default: op`): an explicit permission verdict wins, else only ops.
const MENU_NODE: &str = "mycommand.menu";
/// `/menu reload` permission gate (`default: op`).
const RELOAD_NODE: &str = "mycommand.menu.reload";

#[derive(Clone)]
struct MenuItem {
    slot: u8,
    item: String,
    count: u8,
    name: String,
    lore: String,
    command: String,
}

struct MenuConfig {
    title: String,
    rows: u8,
    items: Vec<MenuItem>,
}

struct Runtime {
    config: MenuConfig,
    /// Opaque `gui-context` instance IDs owned by this plugin.
    open_instances: HashSet<u64>,
}

impl Runtime {
    fn sync_listener_gates(&self) {
        let active = !self.open_instances.is_empty();
        events::set_listening(EventKind::GuiClick, active);
        events::set_listening(EventKind::MenuClose, active);
    }
}

static STATE: Mutex<Option<Runtime>> = Mutex::new(None);

/// Parse the line-based config; `None` when it contains no usable item
/// (caller falls back to the default menu).
fn parse_menu(text: &str) -> Option<MenuConfig> {
    let mut title = None;
    let mut rows = None;
    let mut items: Vec<MenuItem> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("title=") {
            title = Some(value.to_string());
        } else if let Some(value) = line.strip_prefix("rows=") {
            rows = value.trim().parse::<u8>().ok().map(|r| r.clamp(1, 6));
        } else if let Some(value) = line.strip_prefix("item=") {
            let mut parts = value.splitn(6, ';');
            let (Some(slot), Some(item), Some(count), Some(name), Some(lore), Some(command)) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) else {
                continue;
            };
            let Ok(slot) = slot.trim().parse::<u8>() else {
                continue;
            };
            if slot >= 54 {
                continue;
            }
            let count = count.trim().parse::<u8>().unwrap_or(1).clamp(1, 64);
            let entry = MenuItem {
                slot,
                item: item.trim().to_string(),
                count,
                name: name.to_string(),
                lore: lore.to_string(),
                command: command.trim().to_string(),
            };
            // Last definition wins on duplicate slots so rendered icon and click action always match.
            if let Some(existing) = items.iter_mut().find(|it| it.slot == slot) {
                *existing = entry;
            } else {
                items.push(entry);
            }
        }
    }
    let rows = rows.unwrap_or(3);
    let max_slot = rows * 9;
    items.retain(|it| it.slot < max_slot);
    if items.is_empty() {
        return None;
    }
    Some(MenuConfig {
        title: title.unwrap_or_else(|| "&cBeichen &7Menú".to_string()),
        rows,
        items,
    })
}

/// Split `|`-delimited lore text into individual lines (empty string yields an empty Vec).
fn lore_lines(lore: &str) -> Vec<&str> {
    if lore.is_empty() {
        Vec::new()
    } else {
        lore.split('|').collect()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ClickAction<'a> {
    None,
    Close,
    Message { text: &'a str, stay_open: bool },
    ActionBar { text: &'a str, stay_open: bool },
    ConsoleCommand { cmd: &'a str, stay_open: bool },
}

fn parse_click_action(command: &str) -> ClickAction<'_> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return ClickAction::None;
    }
    if trimmed == "%close%" {
        return ClickAction::Close;
    }
    let (stay_open, rest) = match trimmed.strip_prefix("%stayopen%") {
        Some(r) => (true, r.trim()),
        None => (false, trimmed),
    };
    if rest.is_empty() {
        return ClickAction::None;
    }
    if let Some(text) = rest.strip_prefix("%msg%") {
        return ClickAction::Message {
            text: text.trim(),
            stay_open,
        };
    }
    if let Some(text) = rest.strip_prefix("%actionbar%") {
        return ClickAction::ActionBar {
            text: text.trim(),
            stay_open,
        };
    }
    ClickAction::ConsoleCommand {
        cmd: rest,
        stay_open,
    }
}

fn expand_placeholders(raw: &str, player_name: &str, player_uuid: &str) -> String {
    raw.replace("%player%", player_name)
        .replace("%player_uuid%", player_uuid)
}

fn default_config() -> MenuConfig {
    parse_menu(DEFAULT_MENU).unwrap_or_else(|| MenuConfig {
        title: "&cBeichen &7Menú".to_string(),
        rows: 3,
        items: Vec::new(),
    })
}

fn chat_target(sender: &CommandSender) -> ChatTarget {
    match sender.kind {
        SenderKind::Console => ChatTarget::Console,
        SenderKind::Player => ChatTarget::Player(
            sender
                .player
                .clone()
                .unwrap_or_else(|| sender.name.clone()),
        ),
    }
}

fn reply(sender: &CommandSender, legacy: &str) {
    server::send_chat(&chat_target(sender), &legacy_to_json(legacy));
}

/// Build an encoded `item-stack` through the host `inventory` API (zero guest `mc-data` allocation).
fn encode_stack(item: &MenuItem) -> Vec<u8> {
    let item_id = if item.item.contains(':') {
        item.item.clone()
    } else {
        format!("minecraft:{}", item.item)
    };
    let Some(mut stack) = inventory::make_item(&item_id, i32::from(item.count)) else {
        return Vec::new();
    };
    if !item.name.is_empty() {
        stack = inventory::set_item_name(&stack, &legacy_to_json(&item.name));
    }
    let lore = lore_lines(&item.lore);
    if !lore.is_empty() {
        let json_lore: Vec<String> = lore.into_iter().map(legacy_to_json).collect();
        stack = inventory::set_item_lore(&stack, &json_lore);
    }
    stack
}

fn gui_item(item: &MenuItem) -> GuiItem {
    GuiItem {
        slot: i32::from(item.slot),
        stack: encode_stack(item),
    }
}

struct CustomCmd;

impl Guest for CustomCmd {
    fn on_enable() {
        events::register(EventKind::GuiClick, Priority::Normal, false);
        events::register(EventKind::MenuClose, Priority::Monitor, false);
        let stored = storage::get(MENU_KEY).and_then(|bytes| String::from_utf8(bytes).ok());
        let from_storage = stored.as_deref().and_then(parse_menu);
        let source = if from_storage.is_some() {
            "storage"
        } else {
            "default"
        };
        let config = from_storage.unwrap_or_else(default_config);
        let (rows, items) = (config.rows, config.items.len());
        let rt = Runtime {
            config,
            open_instances: HashSet::new(),
        };
        rt.sync_listener_gates();
        *STATE.lock() = Some(rt);
        log::log(
            log::Level::Info,
            &format!("customcmd loaded: {items} menu items, {rows} rows ({source})"),
        );
    }

    fn on_disable() {
        *STATE.lock() = None;
    }

    fn on_event(_handler: u32, event: Event) -> Event {
        match event {
            Event::GuiClick(mut click) => {
                if !matches!(click.kind, GuiKind::Simple) {
                    return Event::GuiClick(click);
                }
                let Some(inst) = gui_context::event_instance() else {
                    return Event::GuiClick(click);
                };
                let (owned, command) = {
                    let guard = STATE.lock();
                    let Some(rt) = guard.as_ref() else {
                        return Event::GuiClick(click);
                    };
                    if !rt.open_instances.contains(&inst) {
                        return Event::GuiClick(click);
                    }
                    let cmd = rt
                        .config
                        .items
                        .iter()
                        .find(|item| i32::from(item.slot) == click.slot)
                        .map(|item| item.command.clone());
                    (true, cmd)
                };
                if !owned {
                    return Event::GuiClick(click);
                }
                let Some(command) = command else {
                    click.result = GuiClickResult::Cancel;
                    return Event::GuiClick(click);
                };
                match parse_click_action(&command) {
                    ClickAction::None => {}
                    ClickAction::Close => {
                        gui::close(&click.player);
                    }
                    ClickAction::Message { text, stay_open } => {
                        let name = server::get_player_info(&click.player)
                            .map(|info| info.name)
                            .unwrap_or_else(|| click.player.clone());
                        let msg = expand_placeholders(text, &name, &click.player);
                        server::send_chat(
                            &ChatTarget::Player(click.player.clone()),
                            &legacy_to_json(&msg),
                        );
                        if !stay_open {
                            gui::close(&click.player);
                        }
                    }
                    ClickAction::ActionBar { text, stay_open } => {
                        let name = server::get_player_info(&click.player)
                            .map(|info| info.name)
                            .unwrap_or_else(|| click.player.clone());
                        let msg = expand_placeholders(text, &name, &click.player);
                        player::send_action_bar(&click.player, &legacy_to_json(&msg));
                        if !stay_open {
                            gui::close(&click.player);
                        }
                    }
                    ClickAction::ConsoleCommand { cmd, stay_open } => {
                        if !player::has_permission(&click.player, MENU_NODE) {
                            gui::close(&click.player);
                        } else {
                            let name = server::get_player_info(&click.player)
                                .map(|info| info.name)
                                .unwrap_or_else(|| click.player.clone());
                            let expanded = expand_placeholders(cmd, &name, &click.player);
                            server::run_command_as_console(&expanded);
                            if !stay_open {
                                gui::close(&click.player);
                            }
                        }
                    }
                }
                click.result = GuiClickResult::Cancel;
                Event::GuiClick(click)
            }
            Event::MenuClose(ev) => {
                if let Some(inst) = gui_context::event_instance() {
                    let mut guard = STATE.lock();
                    if let Some(rt) = guard.as_mut() {
                        if rt.open_instances.remove(&inst) {
                            rt.sync_listener_gates();
                        }
                    }
                }
                Event::MenuClose(ev)
            }
            other => other,
        }
    }

    fn on_command(sender: CommandSender, name: String, args: Vec<String>) -> bool {
        if !name.eq_ignore_ascii_case("menu") {
            return false;
        }
        if args
            .first()
            .is_some_and(|a| a.eq_ignore_ascii_case("reload"))
        {
            let allowed = match sender.kind {
                SenderKind::Console => true,
                SenderKind::Player => {
                    let pid = sender.player.as_deref().unwrap_or(&sender.name);
                    player::has_permission(pid, RELOAD_NODE)
                }
            };
            if !allowed {
                reply(&sender, "&cNo tienes permiso para recargar el menú.");
                return true;
            }
            let stored = storage::get(MENU_KEY).and_then(|bytes| String::from_utf8(bytes).ok());
            let from_storage = stored.as_deref().and_then(parse_menu);
            let source = if from_storage.is_some() {
                "storage"
            } else {
                "default"
            };
            let config = from_storage.unwrap_or_else(default_config);
            let (rows, items) = (config.rows, config.items.len());
            if let Some(rt) = STATE.lock().as_mut() {
                rt.config = config;
            }
            reply(
                &sender,
                &format!("&aMenú recargado: {items} ítems, {rows} filas ({source})."),
            );
            return true;
        }
        if let SenderKind::Console = sender.kind {
            reply(&sender, "&cSolo los jugadores pueden abrir el menú.");
            return true;
        }
        let pid = sender
            .player
            .clone()
            .unwrap_or_else(|| sender.name.clone());
        if !player::has_permission(&pid, MENU_NODE) {
            reply(&sender, "&cNo tienes permiso para abrir el menú.");
            return true;
        }
        if server::get_player_info(&pid).is_none() {
            reply(&sender, "&cJugador no encontrado.");
            return true;
        }
        let (title, rows, items_spec) = {
            let guard = STATE.lock();
            let Some(rt) = guard.as_ref() else {
                return true;
            };
            (
                rt.config.title.clone(),
                rt.config.rows,
                rt.config.items.clone(),
            )
        };
        let items: Vec<GuiItem> = items_spec.iter().map(gui_item).collect();
        gui::open(&pid, &legacy_to_json(&title), i32::from(rows), &items);
        if let Some(inst) = gui_context::current_instance(&pid) {
            let mut guard = STATE.lock();
            if let Some(rt) = guard.as_mut() {
                rt.open_instances.insert(inst);
                rt.sync_listener_gates();
            }
        }
        true
    }

    fn on_tab_complete(sender: CommandSender, label: String, args: Vec<String>) -> Vec<String> {
        if !label.eq_ignore_ascii_case("menu") || args.len() > 1 {
            return Vec::new();
        }
        let can_reload = match sender.kind {
            SenderKind::Console => true,
            SenderKind::Player => {
                let pid = sender.player.as_deref().unwrap_or(&sender.name);
                player::has_permission(pid, RELOAD_NODE)
            }
        };
        if !can_reload {
            return Vec::new();
        }
        let typed = args
            .first()
            .map(|a| a.to_ascii_lowercase())
            .unwrap_or_default();
        if "reload".starts_with(&typed) {
            vec!["reload".to_string()]
        } else {
            Vec::new()
        }
    }

    fn on_task(_task: u32) {}
}

bindings::export!(CustomCmd with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_menu_parses_cleanly() {
        let cfg = parse_menu(DEFAULT_MENU).expect("default menu parses");
        assert_eq!(cfg.rows, 3);
        assert_eq!(cfg.items.len(), 4);
        assert_eq!(cfg.items[0].slot, 11);
        assert_eq!(cfg.items[0].command, "%close%");
    }

    #[test]
    fn parse_menu_deduplicates_slots_and_filters_out_of_range() {
        let raw = "\
title=&bTest
rows=2
item=0;stone;1;First;;say first
item=0;diamond;2;Second;;say second
item=18;emerald;1;OutOfRange;;say nope
";
        let cfg = parse_menu(raw).expect("parses");
        assert_eq!(cfg.rows, 2);
        assert_eq!(cfg.items.len(), 1);
        assert_eq!(cfg.items[0].item, "diamond");
        assert_eq!(cfg.items[0].command, "say second");
    }

    #[test]
    fn lore_lines_splits_pipe_delimiter() {
        assert!(lore_lines("").is_empty());
        assert_eq!(lore_lines("&7Single"), vec!["&7Single"]);
        assert_eq!(lore_lines("&7Line 1|&eLine 2|&aLine 3"), vec!["&7Line 1", "&eLine 2", "&aLine 3"]);
    }

    #[test]
    fn parse_click_action_handles_close_stayopen_msg_actionbar_and_cmd() {
        assert_eq!(parse_click_action(""), ClickAction::None);
        assert_eq!(parse_click_action("%close%"), ClickAction::Close);
        assert_eq!(
            parse_click_action("give %player% diamond 1"),
            ClickAction::ConsoleCommand {
                cmd: "give %player% diamond 1",
                stay_open: false,
            }
        );
        assert_eq!(
            parse_click_action("%stayopen% say hi %player%"),
            ClickAction::ConsoleCommand {
                cmd: "say hi %player%",
                stay_open: true,
            }
        );
        assert_eq!(
            parse_click_action("%msg% &aHello %player%!"),
            ClickAction::Message {
                text: "&aHello %player%!",
                stay_open: false,
            }
        );
        assert_eq!(
            parse_click_action("%stayopen% %actionbar% &eClicked!"),
            ClickAction::ActionBar {
                text: "&eClicked!",
                stay_open: true,
            }
        );
    }

    #[test]
    fn expand_placeholders_replaces_name_and_uuid() {
        assert_eq!(
            expand_placeholders("tp %player% (%player_uuid%)", "Alex", "1234"),
            "tp Alex (1234)"
        );
    }
}
