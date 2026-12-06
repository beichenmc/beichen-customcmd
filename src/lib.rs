//! customcmd — Custom chest-menu plugin (`/menu`) for BeichenMC.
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
//! GUI menus are owned per plugin: the guest remembers which players have
//! its menu open (the `gui-click` event carries no owner field) and only
//! interprets clicks for those.

mod bindings;

use parking_lot::Mutex;

use bindings::beichenmc::plugin::commands::{CommandSender, SenderKind};
use bindings::beichenmc::plugin::events::{self, Event, EventKind, GuiClickResult, GuiKind};
use bindings::beichenmc::plugin::types::{ChatTarget, GuiItem, Priority};
use bindings::beichenmc::plugin::{gui, log, player, server, storage};
use bindings::Guest;
use beichen_plugin_fmt::legacy_to_json;

use mc_protocol::item::{DataComponent, DataComponentPatch, ItemStack};
use mc_protocol::text::Text;
use mc_protocol::Encode;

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

static STATE: Mutex<Option<MenuConfig>> = Mutex::new(None);

/// Parse the line-based config; `None` when it contains no usable item
/// (caller falls back to the default menu).
fn parse_menu(text: &str) -> Option<MenuConfig> {
    let mut title = None;
    let mut rows = None;
    let mut items = Vec::new();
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
                continue; // malformed item line: skip it
            };
            let Ok(slot) = slot.trim().parse::<u8>() else {
                continue;
            };
            if slot >= 54 {
                continue; // GUI grid is at most 6*9 slots
            }
            let count = count.trim().parse::<u8>().unwrap_or(1).clamp(1, 64);
            items.push(MenuItem {
                slot,
                item: item.trim().to_string(),
                count,
                name: name.to_string(),
                lore: lore.to_string(),
                command: command.trim().to_string(),
            });
        }
        // Unknown directives are ignored.
    }
    if items.is_empty() {
        return None;
    }
    Some(MenuConfig {
        title: title.unwrap_or_else(|| "&cBeichen &7Menú".to_string()),
        rows: rows.unwrap_or(3),
        items,
    })
}

/// `DEFAULT_MENU` parsed; the literal fallback keeps a parse bug from ever
/// trapping (it mirrors `DEFAULT_MENU`'s title/rows).
fn default_config() -> MenuConfig {
    parse_menu(DEFAULT_MENU).unwrap_or_else(|| MenuConfig {
        title: "&cBeichen &7Menú".to_string(),
        rows: 3,
        items: Vec::new(),
    })
}

fn with_config<R>(f: impl FnOnce(&MenuConfig) -> R) -> R {
    let mut guard = STATE.lock();
    f(guard.get_or_insert_with(default_config))
}

/// Chat sink for a command sender — console goes to the command reply
/// capture, players get their chat as usual.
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

/// JSON text component (the same conversion the host runs).
fn json_text(json: &str) -> Text {
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(v) => Text::from_nbt(&mc_nbt::json_to_nbt(&v))
            .unwrap_or_else(|_| Text::literal(json)),
        Err(_) => Text::literal(json),
    }
}

/// One config item → one encoded `item-stack` (`custom_name`/`lore` in the
/// patch; an empty name/lore keeps the vanilla presentation).
fn encode_stack(item: &MenuItem) -> Vec<u8> {
    let name = if item.item.contains(':') {
        item.item.clone()
    } else {
        format!("minecraft:{}", item.item)
    };
    let Some(entry) = mc_data::item::Item::from_name(&name) else {
        return Vec::new();
    };
    let mut patch = DataComponentPatch::default();
    if !item.name.is_empty() {
        patch.custom_name(json_text(&legacy_to_json(&item.name)));
    }
    if !item.lore.is_empty() {
        patch.set_named(
            "lore",
            DataComponent::Lore(vec![json_text(&legacy_to_json(&item.lore))]),
        );
    }
    let stack = ItemStack {
        item: entry,
        count: i32::from(item.count),
        patch,
    };
    let mut out = Vec::new();
    stack.encode(&mut out);
    out
}

/// One config item → one `gui-item`.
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
        let stored = storage::get(MENU_KEY).and_then(|bytes| String::from_utf8(bytes).ok());
        let from_storage = stored.as_deref().and_then(parse_menu);
        let source = if from_storage.is_some() {
            "storage"
        } else {
            "default"
        };
        let config = from_storage.unwrap_or_else(default_config);
        let (rows, items) = (config.rows, config.items.len());
        *STATE.lock() = Some(config);
        log::log(
            log::Level::Info,
            &format!("customcmd loaded: {items} menu items, {rows} rows ({source})"),
        );
    }

    fn on_disable() {}

    fn on_event(_handler: u32, event: Event) -> Event {
        let Event::GuiClick(mut click) = event else { return event };
        if !matches!(click.kind, GuiKind::Simple) {
            return Event::GuiClick(click);
        }
        let command = with_config(|config| {
            config
                .items
                .iter()
                .find(|item| i32::from(item.slot) == click.slot)
                .map(|item| item.command.clone())
        });
        let Some(command) = command else {
            // An empty/dead slot of this menu still moves nothing: the menu is
            // display-only, so every click inside it is cancelled (a neutral
            // answer here would let the click engine pick the icon stacks up).
            click.result = GuiClickResult::Cancel;
            return Event::GuiClick(click);
        };
        if !command.is_empty() {
            if command == "%close%" {
                gui::close(&click.player);
            } else if !player::has_permission(&click.player, MENU_NODE) {
                // A console command behind a click is a gamemaster-level action, so a click answers the same
                // op-default `mycommand.menu` node that opens the menu; a refused click only closes the menu.
                gui::close(&click.player);
            } else {
                let (stay_open, cmd) = match command.strip_prefix("%stayopen%") {
                    Some(rest) => (true, rest.trim()),
                    None => (false, command.as_str()),
                };
                // `%player%` is the clicker's profile name (name-or-uuid
                // lookup — the event carries the `player-id`).
                let name = server::get_player_info(&click.player)
                    .map(|info| info.name)
                    .unwrap_or_else(|| click.player.clone());
                server::run_command_as_console(&cmd.replace("%player%", &name));
                if !stay_open {
                    gui::close(&click.player);
                }
            }
        }
        // The icon must never be picked up.
        click.result = GuiClickResult::Cancel;
        Event::GuiClick(click)
    }

    fn on_command(sender: CommandSender, name: String, _args: Vec<String>) -> bool {
        if !name.eq_ignore_ascii_case("menu") {
            return false;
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
        let (title, rows, items) = with_config(|config| {
            (
                config.title.clone(),
                config.rows,
                config.items.iter().map(gui_item).collect::<Vec<_>>(),
            )
        });
        gui::open(&pid, &legacy_to_json(&title), i32::from(rows), &items);
        true
    }

    fn on_tab_complete(_sender: CommandSender, _label: String, _args: Vec<String>) -> Vec<String> {
        Vec::new()
    }

    fn on_task(_task: u32) {}
}

bindings::export!(CustomCmd with_types_in bindings);
