//! `/menu` through the `customcmd` guest (`customcmd.wasm`).
//!
//! The guest gates `/menu` and every icon click on the op-default node `mycommand.menu` (`plugin.toml`
//! `[permissions]`): a non-op is refused at `/menu`, an op opens the menu and an icon's console command runs,
//! and a click that the node does not answer runs nothing and only closes the menu.
//!
//! The guest is staged from `BEICHEN_PLUGIN_WASM_DIR` (a Cargo target dir: the guest lives at
//! `<dir>/wasm32-wasip2/{release,debug}/customcmd.wasm`). The tests skip when it is not built;
//! `BEICHEN_REQUIRE_PLUGIN_WASM=1` makes that a failure.

use std::path::{Path, PathBuf};

use beichen_testkit::{FakeClient, TestServer};

/// The guest's `menu` storage key, seeded before boot (the guest reads it in `on_enable`): slot 0 is a
/// reward icon whose console command gives a golden apple, slot 8 closes the menu.
const MENU_DATA: &str = r#"menu: "title=&cTest\nrows=1\nitem=0;minecraft:golden_apple;1;&bReward;&7reward;give %player% minecraft:golden_apple 1\nitem=8;minecraft:barrier;1;&cClose;&7close;%close%\n"
"#;

const REWARD_SLOT: i16 = 0;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/profiles")
}

/// Boot the `test-mycommand` fixture with the seeded menu. `None` when the guest is not built.
fn boot() -> Option<TestServer> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let built = ["release", "debug"]
        .into_iter()
        .any(|p| beichen_testkit::plugin_wasm_dir(&root).join(p).join("customcmd.wasm").is_file());
    if !built {
        assert!(
            std::env::var("BEICHEN_REQUIRE_PLUGIN_WASM").is_err(),
            "the customcmd guest is not built and BEICHEN_REQUIRE_PLUGIN_WASM is set: \
             (cd plugins && cargo build --release -p customcmd --target wasm32-wasip2)"
        );
        eprintln!("skipping: customcmd.wasm absent");
        return None;
    }
    let mut srv = TestServer::with_profile_dir("test-customcmd", fixtures_dir()).expect("boot the customcmd fixture");
    let data_dir = srv
        .server
        .core.config
        .plugins_dir
        .as_ref()
        .expect("the customcmd profile stages the guest")
        .join("customcmd");
    std::fs::create_dir_all(&data_dir).expect("customcmd data dir");
    std::fs::write(data_dir.join("data.yml"), MENU_DATA).expect("seed the menu");
    beichen_server::plugins::install(&mut srv.server);
    srv.setup_platform();
    Some(srv)
}

/// A connected player; `op` gives it operator level through the console.
fn connect(srv: &mut TestServer, name: &str, op: bool) -> FakeClient {
    let mut c = FakeClient::connect(srv, name);
    c.sync(srv, 20);
    if op {
        srv.cmd(&format!("op {name}"));
        c.sync(srv, 5);
    }
    c
}

/// Open `/menu` and wait for the container to reach the client.
fn open_menu(c: &mut FakeClient, srv: &mut TestServer) {
    c.command(srv, "menu");
    c.until(srv, "the /menu window", 40, |c| c.open_id != 0);
}

#[test]
fn menu_refuses_a_player_without_the_node() {
    let Some(mut srv) = boot() else { return };
    let mut c = connect(&mut srv, "MenuNo", false);
    c.command(&mut srv, "menu");
    c.sync(&mut srv, 10);
    assert_eq!(c.open_id, 0, "a non-op without mycommand.menu opened /menu");
    assert!(
        c.chat.iter().any(|(_, m)| m.contains("No tienes permiso")),
        "the refusal line is missing: {:?}",
        c.chat
    );
}

#[test]
fn op_opens_menu_and_icon_click_runs_its_command() {
    let Some(mut srv) = boot() else { return };
    let mut c = connect(&mut srv, "MenuOp", true);
    open_menu(&mut c, &mut srv);
    assert_eq!(srv.count_item("MenuOp", "minecraft:golden_apple"), 0);
    c.click_open(&mut srv, REWARD_SLOT);
    c.sync(&mut srv, 20);
    assert_eq!(srv.count_item("MenuOp", "minecraft:golden_apple"), 1, "the icon's console command did not run");
    assert_eq!(c.open_id, 0, "an icon without `%stayopen%` closes the menu");
}

#[test]
fn click_without_the_node_runs_nothing() {
    let Some(mut srv) = boot() else { return };
    let mut c = connect(&mut srv, "MenuDeop", true);
    open_menu(&mut c, &mut srv);
    // The menu is already open; the node is revoked before the click.
    srv.cmd("deop MenuDeop");
    c.sync(&mut srv, 5);
    c.click_open(&mut srv, REWARD_SLOT);
    c.sync(&mut srv, 20);
    assert_eq!(
        srv.count_item("MenuDeop", "minecraft:golden_apple"),
        0,
        "a click the mycommand.menu node does not answer ran the icon's console command"
    );
    assert_eq!(c.open_id, 0, "a refused click closes the menu");
}
