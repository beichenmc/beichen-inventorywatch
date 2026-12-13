//! Integration test for the `inventorywatch` guest (`inventorywatch`, mirror library `inventorywatch-core`).
//! Covers the live mirror in both directions, the read-only refusal, the offline round trip,
//! the ender view, and the permission gate.
//!
//! The guest is staged from `BEICHEN_PLUGIN_WASM_DIR` (a Cargo target dir: the guest lives at
//! `<dir>/wasm32-wasip2/{release,debug}/inventorywatch.wasm`). The tests skip when it is not built;
//! `BEICHEN_REQUIRE_PLUGIN_WASM=1` makes that a failure.
//!
//! The UHC spectate camera (`spectate_start` → `inventorywatch_core::open_spectator`) is covered by
//! `uhc_spectator_invsee.rs`: the mirror library is linked into the UHC guest, so that test sees the
//! same `generic_9x6` view.
//!
//! Permission nodes: `invseeplusplus.invsee.view|edit`, `invseeplusplus.endersee.*`.

use std::path::{Path, PathBuf};

use beichen_net::offline_uuid;
use beichen_player::entity::store::EntData;
use beichen_player::PermSnapshot;
use beichen_testkit::{FakeClient, TempWorld, TestServer};
use mc_data::math::BlockPos;
use mc_protocol::item::{ItemStack, Slot};
use mc_protocol::packets::play_clientbound_world as wp;
use mc_protocol::text::TextContent;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/profiles")
}

/// Check the artifact required for all InvSee fixtures, with the usual local skip.
fn invsee_guest_built() -> bool {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let built = ["release", "debug"]
        .into_iter()
        .any(|p| beichen_testkit::plugin_wasm_dir(&root).join(p).join("inventorywatch.wasm").is_file());
    if !built {
        assert!(
            std::env::var("BEICHEN_REQUIRE_PLUGIN_WASM").is_err(),
            "the inventorywatch guest is not built and BEICHEN_REQUIRE_PLUGIN_WASM is set: \
             (cargo build --release -p inventorywatch --target wasm32-wasip2)"
        );
        eprintln!("skipping: inventorywatch.wasm absent");
        return false;
    }
    true
}

/// Boot the `test-invsee` fixture and install the guest. `None` when the guest is not built.
fn boot() -> Option<TestServer> {
    if !invsee_guest_built() {
        return None;
    }
    let mut srv = TestServer::with_profile_dir("test-invsee", fixtures_dir()).expect("boot the invsee fixture");
    beichen_server::plugins::install(&mut srv.server);
    srv.setup_platform();
    Some(srv)
}

/// Inject a LuckPerms snapshot for `name` (no database: the snapshot the permission guest publishes).
fn grant(srv: &mut TestServer, name: &str, nodes: &[(&str, bool)]) {
    srv.server.set_player_perms(offline_uuid(name), Some(PermSnapshot::from_nodes(nodes.iter().copied())));
    srv.tick();
}

fn stack(item: &str, count: i32) -> ItemStack {
    ItemStack {
        item: mc_data::item::Item::from_name(item).unwrap(),
        count,
        patch: Default::default(),
    }
}

/// Seed one container-0 flat slot of `name`'s inventory (flat 36..=44 is the hotbar).
fn set_flat(srv: &mut TestServer, name: &str, flat: usize, s: ItemStack) {
    let p = srv.player_mut(name);
    p.inventory.slots[flat] = Slot(Some(s));
    p.inventory.dirty.insert(flat);
}

fn slot_name(s: &Slot) -> Option<&str> {
    s.0.as_ref().map(|i| i.item.name())
}

fn slot_count(s: &Slot) -> i32 {
    s.0.as_ref().map(|i| i.count).unwrap_or(0)
}

fn title_text(t: &mc_protocol::Text) -> String {
    let head = match &t.content {
        TextContent::Text(s) => s.clone(),
        TextContent::Translatable { key, .. } => key.clone(),
        other => format!("{other:?}"),
    };
    head + &t.extra.iter().map(title_text).collect::<String>()
}

/// `plugins/inventorywatch/invsee.log` contents (the close audit). The guest's storage
/// namespace is its wasm stem (`inventorywatch`); the file keeps the `invsee.log` name.
/// Written through the async storage writer: drain it before reading, or a same-tick close
/// reads an empty file.
fn audit(srv: &TestServer) -> String {
    beichen_world::fswriter::drain();
    let dir = srv.server.core.config.plugins_dir.clone().expect("the staged plugins dir");
    std::fs::read_to_string(dir.join("inventorywatch").join("invsee.log")).unwrap_or_default()
}

/// `plugins/inventorywatch/invsee-queue.txt` contents (the `/invgive` overflow queue).
/// Drained as [`audit`] is.
fn queue(srv: &TestServer) -> String {
    beichen_world::fswriter::drain();
    let dir = srv.server.core.config.plugins_dir.clone().expect("the staged plugins dir");
    std::fs::read_to_string(dir.join("inventorywatch").join("invsee-queue.txt")).unwrap_or_default()
}

/// `players/data/<uuid>.dat` contents. Playerdata writes go through the async storage writer, so
/// drain it first or a same-tick write reads back as the previous contents.
fn pd_read(srv: &TestServer, name: &str) -> beichen_world::playerdata::PlayerData {
    beichen_world::fswriter::drain();
    beichen_world::playerdata::read_player_data(&srv.server.overworld().world.dir, &offline_uuid(name))
}

fn pd_write(srv: &TestServer, name: &str, pd: &beichen_world::playerdata::PlayerData) {
    beichen_world::playerdata::write_player_data(&srv.server.overworld().world.dir, &offline_uuid(name), pd).unwrap();
}

const VIEW_INV: &str = "invseeplusplus.invsee.view";
const EDIT_INV: &str = "invseeplusplus.invsee.edit";
const VIEW_ENDER: &str = "invseeplusplus.endersee.view";
const EDIT_ENDER: &str = "invseeplusplus.endersee.edit";

/// The viewer's `/invsee` (inventory, editable) mirror is live both ways: the view shows the target's
/// hotbar and main rows, the viewer's clicks write to the target at once, and the target's own changes
/// reach the open view without the viewer clicking.
#[test]
fn invsee_mirrors_the_target_and_writes_back_live() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined && ana.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);
    // Diamond in hotbar 0 (mirror slot 0 = wire 36), emerald in main row (mirror 10 = wire 10).
    set_flat(&mut srv, "Ana", 36, stack("minecraft:diamond", 1));
    set_flat(&mut srv, "Ana", 10, stack("minecraft:emerald", 1));
    srv.tick_n(2);
    staff.sync(&mut srv, 5);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ana");
    staff.until(&mut srv, "inventory view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(0) == Some("minecraft:diamond")
    });
    let os = staff.last::<wp::OpenScreen>().expect("OpenScreen for /invsee");
    assert_eq!(title_text(&os.title), "Ana's inventory", "the title names the target");
    assert_eq!(
        staff.open_type,
        mc_data::registry::protocol_id("minecraft:menu", "minecraft:generic_9x6").unwrap(),
        "54-slot chest view"
    );
    assert_eq!(slot_name(&staff.open_stack(10)), Some("minecraft:emerald"), "mirror 10 = main row");

    // Viewer → target: take the diamond; Ana's hotbar empties live. Place it back.
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "diamond taken from the mirror", 3000, |c| {
        c.open_slot_name(0).is_none() && c.carried_name() == Some("minecraft:diamond")
    });
    assert!(srv.player("Ana").inventory.slots[36].0.is_none(), "Ana's hotbar 0 empties live");
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "diamond placed back", 3000, |c| {
        c.open_slot_name(0) == Some("minecraft:diamond") && c.carried_name().is_none()
    });
    assert_eq!(slot_name(&srv.player("Ana").inventory.slots[36]), Some("minecraft:diamond"));
    assert_eq!(slot_count(&srv.player("Ana").inventory.slots[36]), 1);

    // Target → viewer: Ana picks up gold; the open view updates without a click.
    set_flat(&mut srv, "Ana", 20, stack("minecraft:gold_nugget", 3));
    staff.until(&mut srv, "live target→viewer update", 3000, |c| {
        c.open_slot_name(20) == Some("minecraft:gold_nugget")
    });
    assert_eq!(slot_count(&staff.open_stack(20)), 3);

    staff.close_menu(&mut srv);
    staff.until_server(&mut srv, "view closed", 3000, |s| {
        s.players.players.values().any(|p| p.identity.name == "Staff" && p.open_menu.is_none())
    });
    let log = audit(&srv);
    assert!(log.lines().any(|l| l.ends_with(" Staff Ana 0")), "the close audit names the changed mirror slot: {log:?}");
}

/// Without `invseeplusplus.invsee.edit` the view is read-only: a click on the mirror is cancelled and
/// the target's storage does not change. Clicks on the viewer's own slots still work.
#[test]
fn invsee_without_the_edit_node_is_read_only() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined && ana.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true)]);
    set_flat(&mut srv, "Ana", 36, stack("minecraft:diamond", 1));
    srv.tick_n(2);
    staff.sync(&mut srv, 5);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ana");
    staff.until(&mut srv, "read-only view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(0) == Some("minecraft:diamond")
    });

    staff.click_open(&mut srv, 0);
    staff.sync(&mut srv, 5);
    assert_eq!(slot_name(&staff.open_stack(0)), Some("minecraft:diamond"), "the read-only mirror keeps its item");
    assert!(staff.carried_name().is_none(), "a refused click puts nothing on the cursor");
    assert_eq!(slot_name(&srv.player("Ana").inventory.slots[36]), Some("minecraft:diamond"), "the target is untouched");
}

/// `/invsee` without `invseeplusplus.invsee.view` (and not an operator) is refused with the denial
/// text, and no view opens.
#[test]
fn invsee_refuses_a_viewer_without_the_view_node() {
    let Some(mut srv) = boot() else { return };
    let mut bob = FakeClient::connect(&mut srv, "Bob");
    let _ana = FakeClient::connect(&mut srv, "Ana");
    assert!(bob.joined, "join failed");
    bob.command(&mut srv, "invsee Ana");
    bob.sync(&mut srv, 5);
    assert!(
        bob.chat.iter().any(|(_, m)| m.contains("Denied access!")),
        "no denial for /invsee: {:?}",
        bob.chat
    );
    assert_eq!(bob.count(wp::OpenScreen::ID), 0, "a refused viewer got a view");
}

/// A `*` grant (the owner/admin LuckPerms grant) opens `/invsee` as the view node does, and an explicit
/// `invseeplusplus.invsee.view=false` still refuses it: the guest's `[command-permissions]` verdict reads
/// `PermSnapshot::has`, where an exact false beats the root wildcard (LuckPerms `WildcardProcessor`).
#[test]
fn a_root_wildcard_opens_invsee_and_an_explicit_deny_closes_it() {
    let Some(mut srv) = boot() else { return };
    let mut bob = FakeClient::connect(&mut srv, "Bob");
    let mut carl = FakeClient::connect(&mut srv, "Carl");
    let _ana = FakeClient::connect(&mut srv, "Ana");
    assert!(bob.joined && carl.joined, "join failed");
    grant(&mut srv, "Bob", &[("*", true)]);
    grant(&mut srv, "Carl", &[("*", true), (VIEW_INV, false)]);

    bob.command(&mut srv, "invsee Ana");
    bob.sync(&mut srv, 5);
    assert!(!bob.chat.iter().any(|(_, m)| m.contains("Denied access!")), "`*` must open /invsee: {:?}", bob.chat);
    assert!(bob.count(wp::OpenScreen::ID) >= 1, "the `*` holder got no view");

    carl.command(&mut srv, "invsee Ana");
    carl.sync(&mut srv, 5);
    assert!(
        carl.chat.iter().any(|(_, m)| m.contains("Denied access!")),
        "the explicit deny must refuse /invsee: {:?}",
        carl.chat
    );
    assert_eq!(carl.count(wp::OpenScreen::ID), 0, "a denied viewer got a view");
}

/// `/invgive` from a player without `invseeplusplus.give.inventory` (and not an operator) is refused by
/// the guest's handler with the denial text, and the target's inventory does not change. (This was the
/// host's `ops::non_op_is_refused_the_server_native_admin_extras` case before split slice 4.)
#[test]
fn invgive_refuses_a_player_without_the_give_node() {
    let Some(mut srv) = boot() else { return };
    let mut bob = FakeClient::connect(&mut srv, "Bob");
    let _ana = FakeClient::connect(&mut srv, "Ana");
    assert!(bob.joined, "join failed");
    bob.command(&mut srv, "invgive Ana minecraft:stone 1");
    bob.sync(&mut srv, 5);
    assert!(
        bob.chat.iter().any(|(_, m)| m.contains("Denied access!")),
        "no denial for /invgive: {:?}",
        bob.chat
    );
    assert!(
        srv.player("Ana").inventory.slots.iter().all(|s| s.0.is_none()),
        "a refused give changed the target's inventory"
    );
}

/// `/endersee` mirrors `EnderItems`: the view shows the ender slots, a change to the target's ender
/// chest reaches the open view live, and a viewer's take writes back to the target.
#[test]
fn endersee_mirrors_and_writes_the_ender_chest_live() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let _ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_ENDER, true), (EDIT_ENDER, true)]);
    srv.player_mut("Ana").ender_items[3] = Slot(Some(stack("minecraft:diamond_block", 2)));
    srv.tick_n(2);
    staff.sync(&mut srv, 5);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "endersee Ana");
    staff.until(&mut srv, "ender view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(3) == Some("minecraft:diamond_block")
    });
    let os = staff.last::<wp::OpenScreen>().expect("OpenScreen for /endersee");
    assert_eq!(title_text(&os.title), "Ana's enderchest", "the ender title names the target");
    assert_eq!(
        staff.open_type,
        mc_data::registry::protocol_id("minecraft:menu", "minecraft:generic_9x3").unwrap(),
        "27-slot chest view"
    );

    // Target → viewer, live: Ana puts a stack into ender slot 5.
    srv.player_mut("Ana").ender_items[5] = Slot(Some(stack("minecraft:gold_block", 1)));
    staff.until(&mut srv, "live ender change reaches the view", 3000, |c| {
        c.open_slot_name(5) == Some("minecraft:gold_block")
    });

    // Viewer → target: take the diamond blocks; Ana's ender slot empties live.
    staff.click_open(&mut srv, 3);
    staff.until(&mut srv, "ender stack taken", 3000, |c| {
        c.open_slot_name(3).is_none() && c.carried_name() == Some("minecraft:diamond_block")
    });
    assert!(srv.player("Ana").ender_items[3].0.is_none(), "the ender edit lands live");
    staff.close_menu(&mut srv);
    staff.until_server(&mut srv, "ender view closed", 3000, |s| {
        s.players.players.values().any(|p| p.identity.name == "Staff" && p.open_menu.is_none())
    });
    assert!(audit(&srv).contains("Staff Ana 3"), "the ender close audit: {:?}", audit(&srv));
}

/// An offline target's view reads the playerdata file; an edit made while the target is offline is
/// written back on close, and the untouched slices and unmodelled root fields survive the write.
#[test]
fn invsee_offline_target_round_trips_through_playerdata() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    assert!(staff.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);

    let mut pd = beichen_world::playerdata::PlayerData::empty();
    pd.inventory[0] = Slot(Some(stack("minecraft:gold_ingot", 5)));
    pd.inventory[39] = Slot(Some(stack("minecraft:diamond_helmet", 1)));
    pd.root.insert("Health", mc_nbt::Tag::Float(17.5));
    pd_write(&srv, "Ghost", &pd);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ghost");
    staff.until(&mut srv, "offline view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(0) == Some("minecraft:gold_ingot")
    });
    let os = staff.last::<wp::OpenScreen>().expect("OpenScreen for the offline target");
    assert_eq!(title_text(&os.title), "Ghost's inventory");
    assert_eq!(slot_name(&staff.open_stack(39)), Some("minecraft:diamond_helmet"), "mirror 39 = the head armour");

    // Take the gold ingots to the cursor, then park them in mirror slot 1.
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "gold on cursor", 3000, |c| c.carried_name() == Some("minecraft:gold_ingot"));
    staff.click_open(&mut srv, 1);
    staff.until(&mut srv, "gold parked in mirror slot 1", 3000, |c| {
        c.open_slot_name(1) == Some("minecraft:gold_ingot") && c.carried_name().is_none()
    });
    staff.close_menu(&mut srv);
    staff.until_server(&mut srv, "offline view closed", 3000, |s| {
        s.players.players.values().any(|p| p.identity.name == "Staff" && p.open_menu.is_none())
    });

    let back = pd_read(&srv, "Ghost");
    assert_eq!(slot_name(&back.inventory[1]), Some("minecraft:gold_ingot"), "the offline edit reached playerdata");
    assert!(back.inventory[0].0.is_none(), "the source slot emptied");
    assert_eq!(slot_name(&back.inventory[39]), Some("minecraft:diamond_helmet"), "untouched armour survives");
    assert!(back.root.get("Health").is_some(), "unmodelled root fields survive the write");
}

#[test]
fn disconnect_drops_the_invsee_cursor_once() {
    check_invsee_cursor_on_exit(false, false);
}

#[test]
fn stop_and_reboot_preserve_the_invsee_cursor_once() {
    check_invsee_cursor_on_exit(true, false);
}

#[test]
fn stop_flushes_an_offline_invsee_source_before_dropping_the_cursor() {
    check_invsee_cursor_on_exit(true, true);
}

/// Once the source slot has been emptied through the guest, removing the viewer drops the cursor
/// (`PlayerList`,
/// `AbstractContainerMenu`).
fn check_invsee_cursor_on_exit(stop: bool, offline: bool) {
    if !invsee_guest_built() {
        return;
    }
    const STAFF: &str = "Staff";
    const TARGET: &str = "Ana";
    const MARK: &str = "minecraft:netherite_ingot";
    const COUNT: i32 = 5;
    let world = TempWorld::empty().expect("fresh world");
    let mut srv = TestServer::with_profile_dir_over_world("test-invsee", fixtures_dir(), world.path())
        .expect("boot the invsee fixture");
    beichen_server::plugins::install(&mut srv.server);
    srv.setup_platform();
    let mut staff = FakeClient::connect(&mut srv, STAFF);
    assert!(staff.joined);
    srv.tp(STAFF, 0.5, 201.0, 0.5);
    grant(&mut srv, STAFF, &[(VIEW_INV, true), (EDIT_INV, true)]);
    let _target = if offline {
        let mut pd = beichen_world::playerdata::PlayerData::empty();
        pd.inventory[0] = Slot(Some(stack(MARK, COUNT)));
        pd_write(&srv, TARGET, &pd);
        beichen_world::fswriter::drain();
        None
    } else {
        let target = FakeClient::connect(&mut srv, TARGET);
        assert!(target.joined);
        srv.tp(TARGET, 4.5, 201.0, 4.5);
        set_flat(&mut srv, TARGET, 36, stack(MARK, COUNT));
        Some(target)
    };

    staff.command(&mut srv, "invsee Ana");
    staff.until(&mut srv, "InvSee marker visible", 3000, |c| {
        c.open_id != 0 && c.open_slot_name(0) == Some(MARK) && slot_count(&c.open_stack(0)) == COUNT
    });
    staff.click_open(&mut srv, 0);
    staff.until_server(&mut srv, "marker on the server cursor", 3000, |s| {
        s.players.players
            .values()
            .find(|p| p.identity.name == STAFF)
            .and_then(|p| p.open_menu.as_ref())
            .and_then(|menu| menu.carried.0.as_ref())
            .is_some_and(|stack| stack.item.name() == MARK && stack.count == COUNT)
    });
    assert_eq!(staff.carried_name(), Some(MARK));
    assert!(staff.open_stack(0).0.is_none());
    assert_eq!(srv.count_item(STAFF, MARK), 0);
    if offline {
        assert_eq!(
            slot_count(&pd_read(&srv, TARGET).inventory[0]),
            COUNT,
            "the offline edit is still pending while its view is open"
        );
    } else {
        assert_eq!(srv.count_item(TARGET, MARK), 0, "the guest writes the online source slot through");
    }

    if stop {
        beichen_server::tick::save_on_stop(&mut srv.server);
        drop(srv);
        srv = TestServer::with_profile_dir_over_world("test-invsee", fixtures_dir(), world.path())
            .expect("reboot the same world");
        beichen_server::plugins::install(&mut srv.server);
        srv.ensure_chunks(BlockPos::new(0, 201, 0), 1);
        srv.settle_entities();
    } else {
        staff.quit(&mut srv);
        srv.tick_until("InvSee viewer disconnected", 3000, |s| {
            s.players.players.values().all(|p| p.identity.name != STAFF)
        });
        let target_eid = srv.player(TARGET).eid;
        srv.server.save_player_data(target_eid);
        beichen_world::fswriter::drain();
    }

    let saved_count = |name| {
        let uuid = offline_uuid(name);
        let file = world.path().join("players/data").join(format!("{uuid}.dat"));
        let (_, root) = mc_nbt::read_gzip_named(&std::fs::read(file).expect("saved player file"))
            .expect("saved player NBT");
        root.get_list("Inventory")
            .expect("saved inventory")
            .iter()
            .filter_map(|tag| match tag {
                mc_nbt::Tag::Compound(entry) if entry.get_str("id") == Some(MARK) => entry.get_int("count"),
                _ => None,
            })
            .sum::<i32>()
    };
    let (viewer, source) = (saved_count(STAFF), saved_count(TARGET));
    let ground = srv.server.overworld().entities.iter().filter_map(|e| match &e.data {
        EntData::Item { stack, .. } if stack.item.name() == MARK => Some(stack.count),
        _ => None,
    }).sum::<i32>();
    let rejoin = FakeClient::connect(&mut srv, STAFF);
    assert!(rejoin.joined);
    assert_eq!(rejoin.carried_name(), None, "the cursor is not restored from player data");
    assert!(srv.player(STAFF).inventory.carried.0.is_none());
    assert_eq!((viewer, source, ground), (0, 0, COUNT), "marker units in viewer, source, and ground");
}

/// `/invgive` puts stacks into an offline target's storage; a stack that does not fit is queued in
/// the plugin's data directory, and the give reports what was queued.
#[test]
fn invgive_queues_what_does_not_fit_for_the_next_login() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    assert!(staff.joined, "join failed");
    grant(&mut srv, "Staff", &[("invseeplusplus.give.inventory", true)]);
    // Every container slot full of stone: the 64 stone of the give has nowhere to go.
    let mut pd = beichen_world::playerdata::PlayerData::empty();
    for slot in pd.inventory.iter_mut().take(36) {
        *slot = Slot(Some(stack("minecraft:stone", 64)));
    }
    pd_write(&srv, "Ghost", &pd);

    staff.command(&mut srv, "invgive Ghost stone 10");
    staff.sync(&mut srv, 5);
    assert!(staff.chat.iter().any(|(_, m)| m.contains("Queued 10 for next login")), "queue reply: {:?}", staff.chat);
    assert!(queue(&srv).contains(&format!("{} minecraft:stone 10", offline_uuid("Ghost"))), "queue file: {:?}", queue(&srv));
}

/// A view of an offline target is open while another writer (`/invgive`, a playerdata edit) changes the same file.
/// Closing the view writes back only the slots the viewer changed, so the other writer's stack survives. Writing the
/// whole open-time mirror back reverted it (the bug this test fails on before the fix).
#[test]
fn offline_view_close_keeps_a_playerdata_write_made_while_it_was_open() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    assert!(staff.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);

    let mut pd = beichen_world::playerdata::PlayerData::empty();
    pd.inventory[0] = Slot(Some(stack("minecraft:gold_ingot", 5)));
    pd_write(&srv, "Ghost", &pd);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ghost");
    staff.until(&mut srv, "offline view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(0) == Some("minecraft:gold_ingot")
    });
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "gold on cursor", 3000, |c| c.carried_name() == Some("minecraft:gold_ingot"));
    staff.click_open(&mut srv, 1);
    staff.until(&mut srv, "gold parked in mirror slot 1", 3000, |c| {
        c.open_slot_name(1) == Some("minecraft:gold_ingot") && c.carried_name().is_none()
    });

    // Another writer adds diamonds to the same playerdata while the view is open.
    let mut other = pd_read(&srv, "Ghost");
    other.inventory[2] = Slot(Some(stack("minecraft:diamond", 3)));
    pd_write(&srv, "Ghost", &other);

    staff.close_menu(&mut srv);
    staff.until_server(&mut srv, "offline view closed", 3000, |s| {
        s.players.players.values().any(|p| p.identity.name == "Staff" && p.open_menu.is_none())
    });

    let back = pd_read(&srv, "Ghost");
    assert_eq!(slot_name(&back.inventory[1]), Some("minecraft:gold_ingot"), "the viewer's edit reached playerdata");
    assert!(back.inventory[0].0.is_none(), "the source slot emptied");
    assert_eq!(slot_name(&back.inventory[2]), Some("minecraft:diamond"), "the concurrent write was reverted by the close");
    assert_eq!(slot_count(&back.inventory[2]), 3);
}

/// A pending offline take must not lose the viewer's cursor stack when an external restore
/// replaces that pending slot before the viewer deposits it back. Staff takes Ghost's gold
/// (pending empty slot, gold on the cursor), a restore puts diamonds in the slot, and staff
/// clicks the slot to park the gold back. Before the fix the click reached the engine, the
/// engine consumed the cursor stack into the slot, and the applied-grid rebase dropped the
/// slot's edit for the restored diamond — the gold vanished. The precheck now refuses the
/// click before the engine runs: the cursor keeps the gold, the grid shows the diamond, and
/// parking the gold in a clean slot still works.
#[test]
fn offline_deposit_on_a_pending_slot_replaced_externally_loses_nothing() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    assert!(staff.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);

    let mut pd = beichen_world::playerdata::PlayerData::empty();
    pd.inventory[0] = Slot(Some(stack("minecraft:gold_ingot", 5)));
    pd_write(&srv, "Ghost", &pd);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ghost");
    staff.until(&mut srv, "offline view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(0) == Some("minecraft:gold_ingot")
    });

    // Take the gold to the cursor: slot 0 is now a pending offline edit.
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "gold on cursor", 3000, |c| c.carried_name() == Some("minecraft:gold_ingot"));

    // An external restore replaces the pending slot while the gold sits on the cursor.
    let mut other = pd_read(&srv, "Ghost");
    other.inventory[0] = Slot(Some(stack("minecraft:diamond", 3)));
    pd_write(&srv, "Ghost", &other);

    // Depositing the cursor stack back into the replaced slot is refused before the engine
    // runs: the gold stays on the cursor and the grid takes the restored diamond.
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "refused deposit keeps the gold on the cursor", 3000, |c| {
        c.carried_name() == Some("minecraft:gold_ingot") && c.open_slot_name(0) == Some("minecraft:diamond")
    });

    // The refusal is one-shot: parking the gold in a clean slot lands normally.
    staff.click_open(&mut srv, 1);
    staff.until(&mut srv, "gold parked in mirror slot 1", 3000, |c| {
        c.open_slot_name(1) == Some("minecraft:gold_ingot") && c.carried_name().is_none()
    });
    staff.close_menu(&mut srv);
    staff.until_server(&mut srv, "offline view closed", 3000, |s| {
        s.players.players.values().any(|p| p.identity.name == "Staff" && p.open_menu.is_none())
    });

    let back = pd_read(&srv, "Ghost");
    assert_eq!(slot_name(&back.inventory[0]), Some("minecraft:diamond"), "the restored stack survives the refused deposit");
    assert_eq!(slot_count(&back.inventory[0]), 3);
    assert_eq!(slot_name(&back.inventory[1]), Some("minecraft:gold_ingot"), "the cursor gold was parked, not lost");
    assert_eq!(slot_count(&back.inventory[1]), 5);
}

/// The multi-slot form of the same interleaving: a shift-click out of the viewer's own
/// inventory merges into the mirror, so it is precheck-refused whole when any pending slot was
/// replaced externally. Staff holds Ghost's taken gold on the cursor (pending slot 0), a
/// restore replaces slot 0 with diamonds, and a shift-click of staff's own cobble must not
/// distribute into the stale slot (before the fix the cobble vanished into the dropped edit).
#[test]
fn offline_shift_click_into_a_pending_slot_replaced_externally_loses_nothing() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    assert!(staff.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);

    let mut pd = beichen_world::playerdata::PlayerData::empty();
    pd.inventory[0] = Slot(Some(stack("minecraft:gold_ingot", 5)));
    pd_write(&srv, "Ghost", &pd);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ghost");
    staff.until(&mut srv, "offline view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(0) == Some("minecraft:gold_ingot")
    });

    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "gold on cursor", 3000, |c| c.carried_name() == Some("minecraft:gold_ingot"));

    let mut other = pd_read(&srv, "Ghost");
    other.inventory[0] = Slot(Some(stack("minecraft:diamond", 3)));
    pd_write(&srv, "Ghost", &other);

    // Eight cobble in staff's own hotbar (menu slot 81 in the 9x6 view), then shift-click it
    // into the mirror.
    set_flat(&mut srv, "Staff", 36, stack("minecraft:cobblestone", 8));
    staff.sync(&mut srv, 5);
    staff.shift_click_open(&mut srv, 81);
    staff.until(&mut srv, "refused shift keeps the gold on the cursor", 3000, |c| {
        c.carried_name() == Some("minecraft:gold_ingot") && c.open_slot_name(0) == Some("minecraft:diamond")
    });
    assert_eq!(
        slot_count(&srv.player("Staff").inventory.slots[36]),
        8,
        "the shift-clicked cobble stayed in staff's hotbar instead of vanishing into the replaced slot"
    );
    staff.close_menu(&mut srv);
    staff.until_server(&mut srv, "offline view closed", 3000, |s| {
        s.players.players.values().any(|p| p.identity.name == "Staff" && p.open_menu.is_none())
    });

    let back = pd_read(&srv, "Ghost");
    assert_eq!(slot_name(&back.inventory[0]), Some("minecraft:diamond"), "the restored stack survives the refused shift-click");
    assert_eq!(slot_count(&back.inventory[0]), 3);
    assert!(
        !back.inventory.iter().any(|slot| slot_name(slot) == Some("minecraft:cobblestone")),
        "no cobble was distributed into the restored playerdata"
    );
}

/// `/invgive` and `/invclear` apply the `invseeplusplus.exempt.*` check `/invsee` and `/endersee` run: an online
/// target with the exemption refuses a staffer who lacks the bypass, and nothing is given or removed. Before the
/// fix both commands skipped the check entirely.
#[test]
fn invgive_and_invclear_refuse_an_exempt_online_target_without_the_bypass() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let _ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined, "join failed");
    set_flat(&mut srv, "Ana", 36, stack("minecraft:stone", 5));
    grant(&mut srv, "Staff", &[("invseeplusplus.give.inventory", true), ("invseeplusplus.clear.inventory", true)]);
    grant(&mut srv, "Ana", &[("invseeplusplus.exempt.invsee", true)]);

    staff.command(&mut srv, "invgive Ana minecraft:diamond 1");
    staff.sync(&mut srv, 5);
    assert!(
        staff.chat.iter().any(|(_, m)| m.contains("exempt from being spectated")),
        "no exempt refusal for /invgive: {:?}",
        staff.chat
    );
    assert!(
        !srv.player("Ana").inventory.slots.iter().any(|s| slot_name(s) == Some("minecraft:diamond")),
        "a refused invgive still delivered the item"
    );

    staff.command(&mut srv, "invclear Ana");
    staff.sync(&mut srv, 5);
    assert_eq!(
        slot_count(&srv.player("Ana").inventory.slots[36]),
        5,
        "a refused invclear emptied the target: {:?}",
        staff.chat
    );

    // The bypass node opens both commands again.
    grant(
        &mut srv,
        "Staff",
        &[
            ("invseeplusplus.give.inventory", true),
            ("invseeplusplus.clear.inventory", true),
            ("invseeplusplus.bypass-exempt.invsee", true),
        ],
    );
    staff.command(&mut srv, "invgive Ana minecraft:diamond 1");
    staff.sync(&mut srv, 5);
    assert!(
        srv.player("Ana").inventory.slots.iter().any(|s| slot_name(s) == Some("minecraft:diamond")),
        "the bypass holder's invgive is refused: {:?}",
        staff.chat
    );
}

/// Server-side count of `item` across a player's 46 slots plus the cursor of their open menu (a
/// view's cursor lives on the menu; `inventory.carried` carries it only while no menu is open).
fn server_item_total(srv: &TestServer, name: &str, item: &str) -> i32 {
    let p = srv.player(name);
    let mut total = 0;
    for s in p.inventory.slots.iter() {
        if slot_name(s) == Some(item) {
            total += slot_count(s);
        }
    }
    let cursor = p.open_menu.as_ref().map(|m| &m.carried).unwrap_or(&p.inventory.carried);
    if slot_name(cursor) == Some(item) {
        total += slot_count(cursor);
    }
    total
}

/// `/invsee <self>` must never put the same live inventory in both the mirror grid and the
/// viewer's backing slots: that duplicate backing is what makes a later `PICKUP_ALL` collect
/// conserve neither copy. Refuse the command before `open` builds that menu.
#[test]
fn invsee_refuses_self_before_double_click_can_duplicate() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "SelfStaff");
    assert!(staff.joined, "join failed");
    grant(&mut srv, "SelfStaff", &[(VIEW_INV, true), (EDIT_INV, true)]);
    set_flat(&mut srv, "SelfStaff", 36, stack("minecraft:diamond", 10));
    srv.tick_n(2);
    staff.sync(&mut srv, 5);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee SelfStaff");
    staff.sync(&mut srv, 5);

    assert_eq!(
        server_item_total(&srv, "SelfStaff", "minecraft:diamond"),
        10,
        "refusing self-inspection must leave the viewer's inventory untouched"
    );
    assert_eq!(
        staff.count(wp::OpenScreen::ID),
        views,
        "self-inspection opened the duplicate-backed mirror"
    );
    assert!(
        staff
            .chat
            .iter()
            .any(|(_, message)| message.contains("No puedes usar /invsee contigo mismo")),
        "self-inspection was not refused clearly: {:?}",
        staff.chat
    );
}

/// Two viewers of one offline target used to own independent pending shadows, so both could take
/// the same playerdata stack and flush it to their own cursors. Exercise the actual duplication on
/// the vulnerable guest; the fixed guest refuses the second viewer, flushes the first edit on
/// close, and admits the second viewer after that close releases the target.
fn check_offline_second_viewer_refused(ender: bool) {
    const FIRST: &str = "OfflineOne";
    const SECOND: &str = "OfflineTwo";
    const TARGET: &str = "Ghost";
    let Some(mut srv) = boot() else { return };
    let mut first = FakeClient::connect(&mut srv, FIRST);
    let mut second = FakeClient::connect(&mut srv, SECOND);
    assert!(first.joined && second.joined, "join failed");
    let (view_node, edit_node, command) = if ender {
        (VIEW_ENDER, EDIT_ENDER, "endersee")
    } else {
        (VIEW_INV, EDIT_INV, "invsee")
    };
    for viewer in [FIRST, SECOND] {
        grant(&mut srv, viewer, &[(view_node, true), (edit_node, true)]);
    }

    let mut pd = beichen_world::playerdata::PlayerData::empty();
    let slots = if ender {
        &mut pd.ender_items
    } else {
        &mut pd.inventory
    };
    slots[0] = Slot(Some(stack("minecraft:diamond", 8)));
    slots[1] = Slot(Some(stack("minecraft:emerald", 4)));
    pd_write(&srv, TARGET, &pd);

    first.command(&mut srv, &format!("{command} {TARGET}"));
    first.until(&mut srv, "first offline view open", 3000, |c| {
        c.open_id != 0 && c.open_slot_name(0) == Some("minecraft:diamond")
    });
    let second_views = second.count(wp::OpenScreen::ID);
    second.command(&mut srv, &format!("{command} {TARGET}"));
    second.sync(&mut srv, 5);
    let refused = second.open_id == 0;

    first.click_open(&mut srv, 0);
    if !refused {
        second.click_open(&mut srv, 0);
    }
    first.close_menu(&mut srv);
    if !refused {
        second.close_menu(&mut srv);
    }

    assert_eq!(
        server_item_total(&srv, FIRST, "minecraft:diamond")
            + server_item_total(&srv, SECOND, "minecraft:diamond"),
        8,
        "concurrent offline viewers each extracted the same shadow stack"
    );
    if refused {
        assert_eq!(
            second.count(wp::OpenScreen::ID),
            second_views,
            "the second offline viewer got a menu"
        );
        assert!(
            second.chat.iter().any(|(_, message)| {
                message.contains(TARGET)
                    && message.contains(FIRST)
                    && message.contains("ya está siendo visto")
            }),
            "the second offline viewer got no clear conflict message: {:?}",
            second.chat
        );
    }

    let back = pd_read(&srv, TARGET);
    let saved = if ender {
        &back.ender_items
    } else {
        &back.inventory
    };
    assert!(
        saved[0].0.is_none(),
        "the accepted offline extraction was not flushed on close"
    );
    assert_eq!(
        slot_count(&saved[1]),
        4,
        "the untouched offline stack must survive the flush"
    );

    // Closing the first view releases the (target, ender) key. The second staffer can now inspect
    // the freshly flushed shadow and extract the remaining stack exactly once.
    second.command(&mut srv, &format!("{command} {TARGET}"));
    second.until(
        &mut srv,
        "second offline view opens after the first closes",
        3000,
        |c| {
            c.open_id != 0
                && c.open_slot_name(0).is_none()
                && c.open_slot_name(1) == Some("minecraft:emerald")
        },
    );
    second.click_open(&mut srv, 1);
    second.close_menu(&mut srv);
    let back = pd_read(&srv, TARGET);
    let saved = if ender {
        &back.ender_items
    } else {
        &back.inventory
    };
    assert!(
        saved[1].0.is_none(),
        "the next viewer's accepted edit was not flushed"
    );
    assert_eq!(
        server_item_total(&srv, FIRST, "minecraft:emerald")
            + server_item_total(&srv, SECOND, "minecraft:emerald"),
        4,
        "the remaining offline stack was duplicated or lost after the lock was released"
    );
}

#[test]
fn offline_invsee_refuses_a_concurrent_viewer_and_releases_on_close() {
    check_offline_second_viewer_refused(false);
}

#[test]
fn offline_endersee_refuses_a_concurrent_viewer_and_releases_on_close() {
    check_offline_second_viewer_refused(true);
}

/// A target quitting must put its already-open mirrors under the offline single-writer rule. The
/// view's open-time `online` snapshot cannot release the reservation: another staffer still sees
/// the same playerdata stack. The one view that stays may take the stack while the target is
/// offline; when the target rejoins, that offline edit is written into the live inventory and the
/// reservation is released, so a second viewer opens onto the already-emptied slot.
#[test]
fn target_quit_keeps_one_view_and_the_rejoin_applies_its_edit() {
    const FIRST: &str = "QuitViewer";
    const SECOND: &str = "QuitSecond";
    const TARGET: &str = "QuitSource";
    let Some(mut srv) = boot() else { return };
    let mut first = FakeClient::connect(&mut srv, FIRST);
    let mut second = FakeClient::connect(&mut srv, SECOND);
    let mut target = FakeClient::connect(&mut srv, TARGET);
    target.sync(&mut srv, 20);
    set_flat(&mut srv, TARGET, 36, stack("minecraft:diamond", 8));
    for viewer in [FIRST, SECOND] {
        grant(&mut srv, viewer, &[(VIEW_INV, true), (EDIT_INV, true)]);
    }

    first.command(&mut srv, &format!("invsee {TARGET}"));
    first.until(&mut srv, "online view open", 3000, |c| {
        c.open_id != 0 && c.open_slot_name(0) == Some("minecraft:diamond")
    });
    target.quit(&mut srv);

    let second_views = second.count(wp::OpenScreen::ID);
    second.command(&mut srv, &format!("invsee {TARGET}"));
    second.sync(&mut srv, 5);
    assert_eq!(
        second.open_id, 0,
        "a second viewer opened the target's offline shadow"
    );
    assert_eq!(
        second.count(wp::OpenScreen::ID),
        second_views,
        "the refused viewer got a menu"
    );
    assert!(
        second.chat.iter().any(|(_, message)| {
            message.contains(TARGET)
                && message.contains(FIRST)
                && message.contains("ya está siendo visto")
        }),
        "the offline conflict was not reported: {:?}",
        second.chat
    );

    // The edit made after the target left is now an offline edit, even though the view opened
    // while the target was online.
    first.click_open(&mut srv, 0);
    drop(target);
    let mut target = FakeClient::connect(&mut srv, TARGET);
    target.sync(&mut srv, 20);
    assert!(
        srv.player(TARGET).inventory.slots[36].0.is_none(),
        "the rejoined target still holds the stack the kept viewer took offline"
    );

    // The join applied the pending edit and released the reservation, so the second viewer opens
    // onto the emptied slot instead of being refused.
    second.command(&mut srv, &format!("invsee {TARGET}"));
    second.until(&mut srv, "view opens after the join applies the pending edit", 3000, |c| {
        c.open_id != 0 && c.open_slot_name(0).is_none()
    });

    first.close_menu(&mut srv);
    assert_eq!(server_item_total(&srv, FIRST, "minecraft:diamond"), 8);
    assert_eq!(server_item_total(&srv, SECOND, "minecraft:diamond"), 0);
    assert_eq!(server_item_total(&srv, TARGET, "minecraft:diamond"), 0);
}

/// An offline viewer's pending edits own the `(target, ender)` reservation until the target joins.
/// The join writes them into the live inventory and releases the reservation at once, so another
/// viewer opens onto the applied state rather than waiting for the first viewer's next change.
#[test]
fn target_join_flushes_an_offline_edit_and_admits_another_viewer() {
    const FIRST: &str = "JoinViewer";
    const SECOND: &str = "JoinSecond";
    const TARGET: &str = "JoinSource";
    let Some(mut srv) = boot() else { return };
    let mut first = FakeClient::connect(&mut srv, FIRST);
    let mut second = FakeClient::connect(&mut srv, SECOND);
    for viewer in [FIRST, SECOND] {
        grant(&mut srv, viewer, &[(VIEW_INV, true), (EDIT_INV, true)]);
    }

    let mut pd = beichen_world::playerdata::PlayerData::empty();
    pd.inventory[0] = Slot(Some(stack("minecraft:diamond", 8)));
    pd.inventory[1] = Slot(Some(stack("minecraft:emerald", 4)));
    pd_write(&srv, TARGET, &pd);

    first.command(&mut srv, &format!("invsee {TARGET}"));
    first.until(&mut srv, "offline view open", 3000, |c| {
        c.open_id != 0 && c.open_slot_name(0) == Some("minecraft:diamond")
    });
    first.click_open(&mut srv, 0);

    let mut target = FakeClient::connect(&mut srv, TARGET);
    target.sync(&mut srv, 20);
    assert!(
        srv.player(TARGET).inventory.slots[36].0.is_none(),
        "the rejoined target still holds the stack the offline viewer took"
    );

    second.command(&mut srv, &format!("invsee {TARGET}"));
    second.until(&mut srv, "view opens after the join applies the pending edit", 3000, |c| {
        c.open_id != 0 && c.open_slot_name(0).is_none() && c.open_slot_name(1) == Some("minecraft:emerald")
    });
    assert_eq!(server_item_total(&srv, FIRST, "minecraft:diamond"), 8);
    assert_eq!(server_item_total(&srv, SECOND, "minecraft:diamond"), 0);
    assert_eq!(server_item_total(&srv, TARGET, "minecraft:diamond"), 0);
    assert_eq!(server_item_total(&srv, TARGET, "minecraft:emerald"), 4);
}

/// Two mirrors of one online target may coexist while it is online: every click writes through to
/// the live inventory. When the target quits, only one view per (target, ender) may hold offline
/// state — otherwise both viewers take the same pre-quit stack from their own shadow and both
/// flush an empty slot over the one playerdata, duplicating the stack. The earliest-opened view
/// stays as the writer; the later one is closed with a message and has no mirror left to click.
#[test]
fn target_quit_leaves_one_mirror_so_a_stack_is_taken_once() {
    const FIRST: &str = "QuitOne";
    const SECOND: &str = "QuitTwo";
    const TARGET: &str = "QuitStack";
    let Some(mut srv) = boot() else { return };
    let mut first = FakeClient::connect(&mut srv, FIRST);
    let mut second = FakeClient::connect(&mut srv, SECOND);
    let mut target = FakeClient::connect(&mut srv, TARGET);
    target.sync(&mut srv, 20);
    set_flat(&mut srv, TARGET, 36, stack("minecraft:diamond", 8));
    for viewer in [FIRST, SECOND] {
        grant(&mut srv, viewer, &[(VIEW_INV, true), (EDIT_INV, true)]);
    }

    first.command(&mut srv, &format!("invsee {TARGET}"));
    first.until(&mut srv, "first mirror open", 3000, |c| {
        c.open_id != 0 && c.open_slot_name(0) == Some("minecraft:diamond")
    });
    second.command(&mut srv, &format!("invsee {TARGET}"));
    second.until(&mut srv, "second mirror open", 3000, |c| {
        c.open_id != 0 && c.open_slot_name(0) == Some("minecraft:diamond")
    });

    target.quit(&mut srv);
    first.sync(&mut srv, 5);
    second.sync(&mut srv, 5);
    assert!(first.open_id != 0, "the earliest-opened mirror was closed instead of kept");
    let second_still_open = second.open_id != 0;
    if second_still_open {
        second.click_open(&mut srv, 0);
    }
    first.click_open(&mut srv, 0);
    first.close_menu(&mut srv);
    if second.open_id != 0 {
        second.close_menu(&mut srv);
    }

    assert_eq!(
        server_item_total(&srv, FIRST, "minecraft:diamond") + server_item_total(&srv, SECOND, "minecraft:diamond"),
        8,
        "two offline writers duplicated the one pre-quit stack"
    );
    assert!(
        !second_still_open,
        "the later mirror stayed open over the target's playerdata after the target quit"
    );
    assert!(
        second.chat.iter().any(|(_, message)| {
            message.contains(TARGET) && message.contains(FIRST) && message.contains("desconectó")
        }),
        "the force-closed viewer was not told why: {:?}",
        second.chat
    );
    let back = pd_read(&srv, TARGET);
    assert!(
        back.inventory[0].0.is_none(),
        "the taken stack is still saved in the target's playerdata"
    );
}

/// An offline viewer's edit is pending in the mirror copy until the target joins again. `PlayerJoin`
/// fires after the server loaded the saved inventory into the live player and before the joining
/// client can act, so the pending edit must be written to the live inventory there: deferring it
/// to the viewer's next change or close leaves the rejoined target holding the pre-edit stack
/// while the viewer's cursor holds a second copy.
#[test]
fn target_join_applies_an_offline_views_edit_before_it_can_act() {
    const VIEWER: &str = "JoinViewer";
    const TARGET: &str = "JoinTarget";
    let Some(mut srv) = boot() else { return };
    let mut viewer = FakeClient::connect(&mut srv, VIEWER);
    grant(&mut srv, VIEWER, &[(VIEW_INV, true), (EDIT_INV, true)]);

    let mut pd = beichen_world::playerdata::PlayerData::empty();
    pd.inventory[0] = Slot(Some(stack("minecraft:diamond", 8)));
    pd.inventory[1] = Slot(Some(stack("minecraft:emerald", 4)));
    pd_write(&srv, TARGET, &pd);

    viewer.command(&mut srv, &format!("invsee {TARGET}"));
    viewer.until(&mut srv, "offline mirror open", 3000, |c| {
        c.open_id != 0 && c.open_slot_name(0) == Some("minecraft:diamond")
    });
    viewer.click_open(&mut srv, 0);

    let mut target = FakeClient::connect(&mut srv, TARGET);
    assert!(
        srv.player(TARGET).inventory.slots[36].0.is_none(),
        "the target's live inventory still holds the stack the viewer took offline"
    );
    assert_eq!(
        server_item_total(&srv, VIEWER, "minecraft:diamond"),
        8,
        "the viewer's offline extraction was lost when the target joined"
    );
    assert_eq!(
        slot_count(&srv.player(TARGET).inventory.slots[37]),
        4,
        "the target's untouched stack must survive the join"
    );

    target.sync(&mut srv, 10);
    assert!(
        target.inv[36].0.is_none(),
        "the joining client still showed the extracted stack after the join tick"
    );

    viewer.close_menu(&mut srv);
    assert_eq!(server_item_total(&srv, VIEWER, "minecraft:diamond"), 8);
    assert_eq!(
        server_item_total(&srv, TARGET, "minecraft:diamond"),
        0,
        "the extracted stack was duplicated into the rejoined target on close"
    );
}

/// A double-click collect (`PICKUP_ALL`) over a mirror the online target changed inside the lag
/// window must duplicate nothing. The target moves wire 10's diamonds to wire 12 after the
/// viewer's backing grid last updated: the backing still shows them in mirror slot 10 while the
/// live inventory holds them in mirror slot 12. Before the fix the engine collects the phantom
/// copy in slot 10 onto the cursor (the engine consumed it) while the write-through is dropped
/// for the moved slot — Ana keeps the real stack and the cursor holds a copy. After the fix the
/// click is refused before the engine runs and the total never grows.
#[test]
fn double_click_collect_over_a_slot_the_target_moved_duplicates_nothing() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined && ana.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);
    set_flat(&mut srv, "Ana", 10, stack("minecraft:diamond", 5));
    set_flat(&mut srv, "Ana", 11, stack("minecraft:diamond", 5));
    srv.tick_n(2);
    staff.sync(&mut srv, 5);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ana");
    staff.until(&mut srv, "inventory view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(10) == Some("minecraft:diamond")
    });

    // One diamond legitimately on the viewer's cursor: take one, park it in an own slot, pick up
    // one of Ana's diamonds with a right-click (take half of 5 → 3 on the cursor, but any nonzero
    // count drives the collect).
    staff.click_raw_open_single(&mut srv, 10);
    staff.until(&mut srv, "cursor seeds", 3000, |c| c.carried_name() == Some("minecraft:diamond"));

    // The intra-tick race: Ana moves wire 10's diamonds into wire 12 after the mirror's backing
    // grid was last refreshed for this tick. The mutation lands before the click is processed, so
    // the live inventory diverges from the backing inside the click's own tick — exactly what a
    // target shuffling items while staff inspects them produces through its own click packets.
    // The move preserves the count whatever the seeding click left in the slot.
    let moved = std::mem::take(&mut srv.player_mut("Ana").inventory.slots[10]);
    assert!(moved.0.is_some(), "the seeded diamonds are in wire 10");
    srv.player_mut("Ana").inventory.slots[12] = moved;

    // Double-click mirror slot 0 (empty): collect every diamond the backing shows into the cursor.
    // `PICKUP_ALL` (input 6, button 0) with empty change predictions — a wrong prediction only
    // triggers a resync.
    staff.click_predicted(&mut srv, 0, 0, 6, &[], mc_protocol::item::Slot(None));

    let total = server_item_total(&srv, "Ana", "minecraft:diamond") + server_item_total(&srv, "Staff", "minecraft:diamond");
    assert_eq!(total, 10, "no diamond may appear from the stale mirror copy");
    assert!(
        srv.player("Ana").inventory.slots[12].0.is_some(),
        "the target's moved stack survives"
    );
    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 5);
}

/// A quick-craft drag over mirror slots the target changed inside the drag's own window must lose
/// nothing. Staff drags 8 cobble over backing-empty mirror slots 10 and 20; between the addition
/// packets and the commit, Ana fills wire 20 with gold. Before the fix the drag places cobble on
/// the stale-empty backing slot and the write-through is dropped for it: the cobble vanishes (and
/// on a later edit it would overwrite the gold). After the fix the inventory-drag veto refuses the
/// distribution before any quick-craft write.
#[test]
fn a_drag_over_a_slot_the_target_moved_loses_nothing() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined && ana.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);
    srv.tick_n(2);
    staff.sync(&mut srv, 5);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ana");
    staff.until(&mut srv, "inventory view open", 3000, move |c| c.count(wp::OpenScreen::ID) > views);

    // Put 8 cobble on the viewer's cursor through the viewer's own hotbar: seed hotbar flat 36
    // (menu slot 81 in the 9x6 view), click it onto the cursor.
    set_flat(&mut srv, "Staff", 36, stack("minecraft:cobblestone", 8));
    staff.sync(&mut srv, 5);
    staff.click_open(&mut srv, 81);
    staff.until(&mut srv, "cobble on cursor", 3000, |c| {
        c.carried_name() == Some("minecraft:cobblestone") && c.carried.0.as_ref().map(|i| i.count) == Some(8)
    });

    // Right-drag over mirror slots 10 and 20 (both backing-empty): start, two additions, then the
    // target fills wire 20 before the end packet commits the distribution.
    const QC_INPUT: i32 = 5;
    const RIGHT_ONE_PER_SLOT: i8 = 1 << 2;
    staff.click_predicted(&mut srv, -999, RIGHT_ONE_PER_SLOT, QC_INPUT, &[], mc_protocol::item::Slot(None));
    staff.click_predicted(&mut srv, 10, RIGHT_ONE_PER_SLOT | 1, QC_INPUT, &[], mc_protocol::item::Slot(None));
    staff.click_predicted(&mut srv, 20, RIGHT_ONE_PER_SLOT | 1, QC_INPUT, &[], mc_protocol::item::Slot(None));
    srv.player_mut("Ana").inventory.slots[20] = mc_protocol::item::Slot(Some(stack("minecraft:gold_ingot", 1)));
    staff.click_predicted(&mut srv, -999, RIGHT_ONE_PER_SLOT | 2, QC_INPUT, &[], mc_protocol::item::Slot(None));

    let cobble = server_item_total(&srv, "Staff", "minecraft:cobblestone") + server_item_total(&srv, "Ana", "minecraft:cobblestone");
    assert_eq!(cobble, 8, "the dragged cobble may not vanish into a stale mirror slot");
    assert_eq!(
        slot_name(&srv.player("Ana").inventory.slots[20]),
        Some("minecraft:gold_ingot"),
        "the target's concurrent write survives"
    );
    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 5);
}

/// The ender view is the same mirror: a double-click collect after the target shuffles its ender
/// chest inside the lag window duplicates nothing either.
#[test]
fn endersee_double_click_over_a_slot_the_target_moved_duplicates_nothing() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined && ana.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_ENDER, true), (EDIT_ENDER, true)]);
    srv.player_mut("Ana").ender_items[3] = mc_protocol::item::Slot(Some(stack("minecraft:diamond", 5)));
    srv.player_mut("Ana").ender_items[4] = mc_protocol::item::Slot(Some(stack("minecraft:diamond", 5)));
    srv.tick_n(2);
    staff.sync(&mut srv, 5);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "endersee Ana");
    staff.until(&mut srv, "ender view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(3) == Some("minecraft:diamond")
    });

    staff.click_raw_open_single(&mut srv, 3);
    staff.until(&mut srv, "cursor seeds", 3000, |c| c.carried_name() == Some("minecraft:diamond"));

    // The target moves ender slot 3's diamonds into ender slot 8 inside the lag window.
    let moved = std::mem::take(&mut srv.player_mut("Ana").ender_items[3]);
    assert!(moved.0.is_some(), "the seeded diamonds are in ender slot 3");
    srv.player_mut("Ana").ender_items[8] = moved;

    staff.click_predicted(&mut srv, 0, 0, 6, &[], mc_protocol::item::Slot(None));

    let ana_ender: i32 = (0..27)
        .filter(|&i| slot_name(&srv.player("Ana").ender_items[i]) == Some("minecraft:diamond"))
        .map(|i| slot_count(&srv.player("Ana").ender_items[i]))
        .sum();
    let total = ana_ender + server_item_total(&srv, "Staff", "minecraft:diamond");
    assert_eq!(total, 10, "no diamond may appear from the stale ender mirror copy");
    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 5);
}

/// Single-slot behaviour is unchanged: a plain pickup on a mirror slot the target did NOT touch
/// still lands even while another mirror slot diverged, and a plain pickup on the very slot the
/// target moved is still refused. Both already held before the multi-slot fix.
#[test]
fn single_slot_clicks_keep_their_per_slot_staleness_rule() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined && ana.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);
    set_flat(&mut srv, "Ana", 10, stack("minecraft:diamond", 3));
    set_flat(&mut srv, "Ana", 11, stack("minecraft:emerald", 2));
    srv.tick_n(2);
    staff.sync(&mut srv, 5);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ana");
    staff.until(&mut srv, "inventory view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(11) == Some("minecraft:emerald")
    });

    // The target empties wire 10 inside the lag window; wire 11 is untouched.
    srv.player_mut("Ana").inventory.slots[10] = mc_protocol::item::Slot(None);

    // A plain pickup of the untouched emerald (mirror slot 11) still works.
    staff.click_open(&mut srv, 11);
    staff.until(&mut srv, "untouched slot pickup lands", 3000, |c| c.carried_name() == Some("minecraft:emerald"));
    staff.click_open(&mut srv, 11);
    staff.until(&mut srv, "emerald placed back", 3000, |c| {
        c.open_slot_name(11) == Some("minecraft:emerald") && c.carried_name().is_none()
    });

    // A plain pickup of the moved diamond slot is refused: the cursor stays empty.
    staff.click_open(&mut srv, 10);
    staff.sync(&mut srv, 5);
    assert!(staff.carried_name().is_none(), "a pickup of the moved slot is refused");
    assert!(
        srv.player("Ana").inventory.slots[10].0.is_none(),
        "the target's empty value survives the refused click"
    );
    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 5);
}

/// Replacing an open mirror must close the old target's view before the new one is recorded. The
/// host defers the old `MenuClose` until the command's guest window ends; applying that stale grid
/// to the new target overwrote the new target and removed the view that still protected its GUI.
#[test]
fn replacing_invsee_target_neither_overwrites_the_new_target_nor_drops_its_view() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let ana = FakeClient::connect(&mut srv, "Ana");
    let bob = FakeClient::connect(&mut srv, "Bob");
    assert!(staff.joined && ana.joined && bob.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);
    set_flat(&mut srv, "Ana", 36, stack("minecraft:diamond", 1));
    set_flat(&mut srv, "Bob", 36, stack("minecraft:emerald", 1));
    srv.tick_n(2);
    staff.sync(&mut srv, 5);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ana");
    staff.until(&mut srv, "Ana view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(0) == Some("minecraft:diamond")
    });
    staff.command(&mut srv, "invsee Bob");
    staff.until(&mut srv, "Bob view replaces Ana", 3000, |c| {
        c.count(wp::OpenScreen::ID) > views + 1 && c.open_slot_name(0) == Some("minecraft:emerald")
    });
    assert_eq!(
        slot_name(&srv.player("Bob").inventory.slots[36]),
        Some("minecraft:emerald"),
        "Ana's deferred close must not overwrite Bob"
    );
    assert_ne!(staff.open_id, 0, "Bob's GUI remains open");

    // The replacement view still owns click protection and live updates.
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "Bob emerald picked up", 3000, |c| c.carried_name() == Some("minecraft:emerald"));
    assert!(srv.player("Bob").inventory.slots[36].0.is_none(), "the retained editable view writes to Bob");
    set_flat(&mut srv, "Bob", 37, stack("minecraft:gold_ingot", 2));
    staff.until(&mut srv, "Bob mirror remains live", 3000, |c| c.open_slot_name(1) == Some("minecraft:gold_ingot"));
    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 5);
}

/// Retiring an offline mirror to open another target still flushes its pending edits. Only the
/// stale close event is ignored; the old view's accepted changes must reach its own playerdata.
#[test]
fn replacing_an_offline_invsee_target_persists_the_old_views_edits() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined && ana.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);
    let mut pd = beichen_world::playerdata::PlayerData::empty();
    pd.inventory[0] = Slot(Some(stack("minecraft:diamond", 3)));
    pd_write(&srv, "Ghost", &pd);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ghost");
    staff.until(&mut srv, "Ghost view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(0) == Some("minecraft:diamond")
    });
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "Ghost diamond on cursor", 3000, |c| c.carried_name() == Some("minecraft:diamond"));
    staff.click_open(&mut srv, 1);
    staff.until(&mut srv, "Ghost diamond parked", 3000, |c| {
        c.open_slot_name(1) == Some("minecraft:diamond") && c.carried_name().is_none()
    });

    staff.command(&mut srv, "invsee Ana");
    staff.until(&mut srv, "Ana replaces Ghost", 3000, |c| c.count(wp::OpenScreen::ID) > views + 1);
    let back = pd_read(&srv, "Ghost");
    assert!(back.inventory[0].0.is_none(), "the retired view's source edit was flushed");
    assert_eq!(slot_count(&back.inventory[1]), 3, "the retired view's destination edit was flushed");
    assert!(srv.player("Ana").inventory.slots[1].0.is_none(), "Ghost's stale grid did not touch Ana");
    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 5);
}

/// Shift-click from the viewer's own inventory into a mirror slot the target changed inside the
/// lag window must be refused whole: the click engine must not consume the stack before the stale
/// mirror write is dropped by `split_moved`.
#[test]
fn bottom_shift_click_into_a_moved_mirror_slot_loses_nothing() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined && ana.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);
    srv.tick_n(2);
    staff.sync(&mut srv, 5);
    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ana");
    staff.until(&mut srv, "inventory view open", 3000, move |c| c.count(wp::OpenScreen::ID) > views);

    set_flat(&mut srv, "Staff", 36, stack("minecraft:cobblestone", 8));
    staff.sync(&mut srv, 5);
    srv.player_mut("Ana").inventory.slots[10] = Slot(Some(stack("minecraft:gold_ingot", 1)));
    staff.shift_click_open(&mut srv, 81);
    staff.sync(&mut srv, 5);

    assert_eq!(slot_count(&srv.player("Staff").inventory.slots[36]), 8, "the refused shift-click keeps the viewer's stack");
    assert!(staff.carried_name().is_none());
    assert_eq!(slot_name(&srv.player("Ana").inventory.slots[10]), Some("minecraft:gold_ingot"));
    assert_eq!(slot_count(&srv.player("Ana").inventory.slots[10]), 1);
    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 5);
}

/// A double-click collect started in the viewer's bottom inventory scans the whole menu, including
/// a mirror slot the target moved. It must be refused just like a collect started on the mirror.
#[test]
fn bottom_double_click_over_a_moved_mirror_slot_duplicates_nothing() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined && ana.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);
    set_flat(&mut srv, "Ana", 10, stack("minecraft:diamond", 5));
    srv.tick_n(2);
    staff.sync(&mut srv, 5);
    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ana");
    staff.until(&mut srv, "inventory view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(10) == Some("minecraft:diamond")
    });

    set_flat(&mut srv, "Staff", 36, stack("minecraft:diamond", 1));
    staff.sync(&mut srv, 5);
    staff.click_open(&mut srv, 81);
    staff.until(&mut srv, "viewer diamond on cursor", 3000, |c| c.carried_name() == Some("minecraft:diamond"));
    let moved = std::mem::take(&mut srv.player_mut("Ana").inventory.slots[10]);
    srv.player_mut("Ana").inventory.slots[12] = moved;
    staff.click_predicted(&mut srv, 82, 0, 6, &[], mc_protocol::item::Slot(None));

    let total = server_item_total(&srv, "Ana", "minecraft:diamond") + server_item_total(&srv, "Staff", "minecraft:diamond");
    assert_eq!(total, 6, "a bottom-started collect may not duplicate the stale mirror stack");
    assert_eq!(slot_count(&srv.player("Ana").inventory.slots[12]), 5);
    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 5);
}

/// Quick-craft started in the bottom inventory can still distribute onto the mirror. A target change
/// between its additions and commit must veto the whole drag before the stale slot loses cobble.
#[test]
fn bottom_started_quick_craft_over_a_moved_mirror_slot_loses_nothing() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    let ana = FakeClient::connect(&mut srv, "Ana");
    assert!(staff.joined && ana.joined, "join failed");
    grant(&mut srv, "Staff", &[(VIEW_INV, true), (EDIT_INV, true)]);
    srv.tick_n(2);
    staff.sync(&mut srv, 5);
    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ana");
    staff.until(&mut srv, "inventory view open", 3000, move |c| c.count(wp::OpenScreen::ID) > views);

    set_flat(&mut srv, "Staff", 36, stack("minecraft:cobblestone", 8));
    staff.sync(&mut srv, 5);
    staff.click_open(&mut srv, 81);
    staff.until(&mut srv, "cobble on cursor", 3000, |c| c.carried_name() == Some("minecraft:cobblestone"));
    const QC_INPUT: i32 = 5;
    const RIGHT_ONE_PER_SLOT: i8 = 1 << 2;
    staff.click_predicted(&mut srv, 82, RIGHT_ONE_PER_SLOT, QC_INPUT, &[], mc_protocol::item::Slot(None));
    staff.click_predicted(&mut srv, 10, RIGHT_ONE_PER_SLOT | 1, QC_INPUT, &[], mc_protocol::item::Slot(None));
    srv.player_mut("Ana").inventory.slots[10] = Slot(Some(stack("minecraft:gold_ingot", 1)));
    staff.click_predicted(&mut srv, -999, RIGHT_ONE_PER_SLOT | 2, QC_INPUT, &[], mc_protocol::item::Slot(None));

    let cobble = server_item_total(&srv, "Staff", "minecraft:cobblestone") + server_item_total(&srv, "Ana", "minecraft:cobblestone");
    assert_eq!(cobble, 8, "the refused bottom-started drag keeps every cobble");
    assert_eq!(slot_name(&srv.player("Ana").inventory.slots[10]), Some("minecraft:gold_ingot"));
    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 5);
}

/// `/endergive` overflow must remember that the stack belongs to the ender chest. Old three-field
/// queue lines remain inventory grants; new lines carry the destination through every requeue.
#[test]
fn endergive_overflow_is_delivered_to_the_ender_chest_on_join() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    assert!(staff.joined, "join failed");
    grant(&mut srv, "Staff", &[("invseeplusplus.give.enderchest", true)]);
    let mut pd = beichen_world::playerdata::PlayerData::empty();
    for slot in pd.ender_items.iter_mut() {
        *slot = Slot(Some(stack("minecraft:stone", 64)));
    }
    pd_write(&srv, "Ghost", &pd);

    staff.command(&mut srv, "endergive Ghost diamond 10");
    staff.sync(&mut srv, 5);
    let queued = queue(&srv);
    assert!(
        queued.contains(&format!("{} minecraft:diamond 10 ender", offline_uuid("Ghost"))),
        "the queue persists the ender destination: {queued:?}"
    );

    // Make room after the overflow was queued, then join: the queued stack must fill the ender
    // chest, not the main inventory.
    let mut room = pd_read(&srv, "Ghost");
    room.ender_items[0] = Slot(None);
    pd_write(&srv, "Ghost", &room);
    let mut ghost = FakeClient::connect(&mut srv, "Ghost");
    ghost.until_server(&mut srv, "queued ender stack delivered", 3000, |s| {
        s.find_player("Ghost")
            .and_then(|eid| s.players.players.get(&eid))
            .is_some_and(|p| p.ender_items[0].0.as_ref().is_some_and(|s| s.item.name() == "minecraft:diamond"))
    });
    assert_eq!(slot_count(&srv.player("Ghost").ender_items[0]), 10);
    assert!(srv.player("Ghost").inventory.slots.iter().all(|s| s.0.as_ref().is_none_or(|s| s.item.name() != "minecraft:diamond")));
    assert!(queue(&srv).is_empty(), "the delivered stack leaves the queue");
}

/// Exercise both directions with the production UHC profile (standalone InvSee
/// and the UHC guest). On 9547c1cfc, the deferred UHC close has no owner and
/// consumes the new mirror; the stale editable close can clear the target.
#[test]
fn replacing_uhc_and_invsee_does_not_touch_the_target_or_lose_the_mirror() {
    // Needs the `uhc` profile and both guests staged in the (disposable) tree under test;
    // a standalone inventorywatch run stages neither, so skip instead of panicking in
    // `with_profile`. `BEICHEN_REQUIRE_PLUGIN_WASM=1` still turns the skip into a failure.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target = beichen_testkit::plugin_wasm_dir(&root);
    let uhc_built = ["release", "debug"]
        .into_iter()
        .any(|p| target.join(p).join("uhc.wasm").is_file());
    let uhc_profile = beichen_testkit::repo_profiles_dir().join("uhc.toml").is_file();
    if !uhc_built || !uhc_profile || !invsee_guest_built() {
        assert!(
            std::env::var("BEICHEN_REQUIRE_PLUGIN_WASM").is_err(),
            "the uhc profile/guest is not staged and BEICHEN_REQUIRE_PLUGIN_WASM is set"
        );
        eprintln!("skipping: uhc profile/guest not staged in this tree");
        return;
    }
    let mut srv = TestServer::with_profile("uhc").expect("UHC plus InvSee profile");
    beichen_server::plugins::install(&mut srv.server);
    srv.setup_platform();
    let mut read = FakeClient::connect(&mut srv, "ReadStaff");
    let mut edit = FakeClient::connect(&mut srv, "EditStaff");
    let mut target = FakeClient::connect(&mut srv, "MirrorTarget");
    target.sync(&mut srv, 20);
    grant(&mut srv, "ReadStaff", &[(VIEW_INV, true), (EDIT_INV, false), ("uhc.host", true)]);
    grant(&mut srv, "EditStaff", &[(VIEW_INV, true), (EDIT_INV, true), ("uhc.host", true)]);
    set_flat(&mut srv, "MirrorTarget", 36, stack("minecraft:diamond", 2));
    // A real UHC `SimpleMenu` (`/uhcteam manager`) replaces each staff
    // member's open GUI with the mirror, and back again for the editable one.
    for c in [&mut read, &mut edit] {
        let before = c.open_id;
        c.command(&mut srv, "uhcteam manager");
        c.until(&mut srv, "UHC menu open", 400, |c| c.open_id != 0 && c.open_id != before);
        c.command(&mut srv, "invsee MirrorTarget");
        c.until(&mut srv, "standalone InvSee replaced the UHC menu", 400, |c| {
            c.open_slot_name(0) == Some("minecraft:diamond")
        });
        c.barrier(&mut srv);
        assert_eq!(slot_count(&srv.player("MirrorTarget").inventory.slots[36]), 2);
    }

    // The read-only replacement still receives the target's live updates
    // and cannot move a diamond in either pickup path.
    set_flat(&mut srv, "MirrorTarget", 37, stack("minecraft:emerald", 3));
    read.until(&mut srv, "replacement mirror still tracks the target", 400, |c| {
        c.open_slot_name(1) == Some("minecraft:emerald")
    });
    read.click_open(&mut srv, 0);
    read.shift_click_open(&mut srv, 0);
    read.barrier(&mut srv);
    assert!(read.carried_name().is_none());
    assert_eq!(read.open_slot_name(0), Some("minecraft:diamond"));
    assert_eq!(srv.count_item("ReadStaff", "minecraft:diamond"), 0);
    read.close_menu(&mut srv);
    read.command(&mut srv, "invsee MirrorTarget");
    read.until(&mut srv, "immediate mirror reopen", 400, |c| c.open_slot_name(0) == Some("minecraft:diamond"));
    read.shift_click_open(&mut srv, 0);
    read.barrier(&mut srv);
    assert_eq!(srv.count_item("ReadStaff", "minecraft:diamond"), 0);

    // The other staff member replaces their editable view with a UHC menu.
    // The old view's close can finalize only that view, not the new GUI.
    let mirror = edit.open_id;
    edit.command(&mut srv, "uhcteam manager");
    edit.until(&mut srv, "UHC menu replaced the editable mirror", 400, |c| {
        c.open_id != 0 && c.open_id != mirror && c.open_slot_name(0) != Some("minecraft:diamond")
    });
    let menu = edit.open_id;
    edit.click_open(&mut srv, 0);
    edit.barrier(&mut srv);
    // Slot 0 is act-less only while no team exists (`TeamManager` fills slots from 0 and slot 0
    // opens `TeamResetor` once a team is seeded), so the invariant that matters is that the
    // retired mirror cannot answer this click; the target checks below hold either way.
    assert_ne!(edit.open_id, mirror, "the retired mirror cannot answer the UHC menu's click");
    edit.close_menu(&mut srv);
    edit.command(&mut srv, "uhcteam manager");
    edit.until(&mut srv, "UHC menu reopens at once", 400, |c| c.open_id != 0 && c.open_id != menu);
    edit.close_menu(&mut srv);
    assert_eq!(slot_count(&srv.player("MirrorTarget").inventory.slots[36]), 2);
    assert_eq!(slot_count(&srv.player("MirrorTarget").inventory.slots[37]), 3);
    assert_eq!(srv.count_item("EditStaff", "minecraft:diamond"), 0);
}

/// Deliver the real guest PlayerQuit before the normal menu-close, to prove
/// that quit itself cleans up one viewer and not the other. The base guest
/// at 65827b60b had no PlayerQuit mirror cleanup.
#[test]
fn quit_alone_stops_live_updates_for_only_the_leaving_viewer() {
    let Some(mut srv) = boot() else { return };
    let mut leaving = FakeClient::connect(&mut srv, "QuitMirror");
    let mut staying = FakeClient::connect(&mut srv, "StayMirror");
    let mut target = FakeClient::connect(&mut srv, "QuitTarget");
    target.sync(&mut srv, 20);
    set_flat(&mut srv, "QuitTarget", 36, stack("minecraft:diamond", 1));
    for (user, c) in [("QuitMirror", &mut leaving), ("StayMirror", &mut staying)] {
        grant(&mut srv, user, &[(VIEW_INV, true), (EDIT_INV, false)]);
        c.command(&mut srv, "invsee QuitTarget");
        c.until(&mut srv, "read-only mirror open", 400, |c| c.open_slot_name(0) == Some("minecraft:diamond"));
    }

    let eid = srv.eid("QuitMirror");
    let mut game = srv.server.services.game.take().into_inner().expect("InvSee guest installed");
    game.on_quit(&mut srv.server, eid);
    srv.server.services.game.set(game);
    assert!(srv.player("QuitMirror").open_menu.is_some(), "no close hook was delivered");
    assert!(audit(&srv).contains("QuitMirror QuitTarget -"));
    assert!(!audit(&srv).contains("StayMirror QuitTarget"));

    set_flat(&mut srv, "QuitTarget", 37, stack("minecraft:emerald", 1));
    staying.until(&mut srv, "other mirror receives the update", 400, |c| {
        c.open_slot_name(1) == Some("minecraft:emerald")
    });
    leaving.barrier(&mut srv);
    assert!(leaving.open_slot_name(1).is_none(), "the quit viewer is no longer mirrored");
}

/// An offline mirror holds un-flushed edits while `/invgive` writes the same playerdata. The gift
/// used to land in the slot the viewer had already edited (the file did not hold that edit yet), and
/// the pending slot overwrote it at the target's join — the stack was destroyed and the queue had
/// already dropped it. The give now goes through the mirror's writer (`edit_offline`): the viewer's
/// edits are flushed first, the gift lands in the next free slot, and the open mirror shows it.
#[test]
fn invgive_offline_flushes_an_open_mirror_before_its_gift() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    assert!(staff.joined, "join failed");
    grant(
        &mut srv,
        "Staff",
        &[(VIEW_INV, true), (EDIT_INV, true), ("invseeplusplus.give.inventory", true)],
    );

    let mut pd = beichen_world::playerdata::PlayerData::empty();
    pd.inventory[0] = Slot(Some(stack("minecraft:gold_ingot", 5)));
    pd_write(&srv, "Ghost", &pd);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ghost");
    staff.until(&mut srv, "offline view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(0) == Some("minecraft:gold_ingot")
    });
    // Move the gold from mirror slot 0 to slot 1: the file still holds it at slot 0, so the give's
    // first empty slot is 1 — the slot the viewer's pending edit owns.
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "gold on cursor", 3000, |c| c.carried_name() == Some("minecraft:gold_ingot"));
    staff.click_open(&mut srv, 1);
    staff.until(&mut srv, "gold parked in mirror slot 1", 3000, |c| {
        c.open_slot_name(1) == Some("minecraft:gold_ingot") && c.carried_name().is_none()
    });

    staff.command(&mut srv, "invgive Ghost diamond 7");
    staff.sync(&mut srv, 3);
    assert!(
        staff.chat.iter().any(|(_, m)| m.contains("Given")),
        "the give ran: {:?}",
        staff.chat
    );
    // The playerdata now holds the viewer's gold at slot 1 and the gift past it: the flush ran
    // before the give, so the gift did not land in the slot the viewer's pending edit owned.
    assert_eq!(
        slot_name(&pd_read(&srv, "Ghost").inventory[1]),
        Some("minecraft:gold_ingot"),
        "the viewer's pending edit reached the playerdata before the give"
    );
    assert_eq!(
        slot_count(&pd_read(&srv, "Ghost").inventory[0]),
        7,
        "the gift took the slot the flush freed, not the pending one"
    );

    // The target joins: `switch_to_live` writes the pending slots and re-reads the live inventory.
    let mut ghost = FakeClient::connect(&mut srv, "Ghost");
    assert!(ghost.joined, "Ghost join failed");
    ghost.sync(&mut srv, 2);
    assert_eq!(
        server_item_total(&srv, "Ghost", "minecraft:diamond"),
        7,
        "the gift survives the join (it landed past the viewer's pending slot): {:?}",
        srv.player("Ghost").inventory.slots
    );
    assert_eq!(
        server_item_total(&srv, "Ghost", "minecraft:gold_ingot"),
        5,
        "the viewer's edit reached the live inventory: {:?}",
        srv.player("Ghost").inventory.slots
    );
}

/// The join order of the two writes: a queued `/invgive` stack is delivered by `drain_queue` into
/// the live inventory, and the mirror's pending offline edits are written by `switch_to_live`. With
/// the drain first, the switch overwrote a stack that had just landed in a pending slot (the queue
/// file had already dropped it, so it was gone). The mirror now goes first, so the delivery fills
/// the slots the viewer left free.
#[test]
fn a_join_delivers_the_offline_give_queue_after_the_mirror_edits() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    assert!(staff.joined, "join failed");
    grant(
        &mut srv,
        "Staff",
        &[
            (VIEW_INV, true),
            (EDIT_INV, true),
            ("invseeplusplus.give.inventory", true),
            ("invseeplusplus.clear.inventory", true),
        ],
    );

    // Every container slot full of stone: the diamond give has nowhere to go and queues.
    let mut pd = beichen_world::playerdata::PlayerData::empty();
    for slot in pd.inventory.iter_mut().take(36) {
        *slot = Slot(Some(stack("minecraft:stone", 64)));
    }
    pd_write(&srv, "Ghost", &pd);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ghost");
    staff.until(&mut srv, "offline view open", 3000, move |c| {
        c.count(wp::OpenScreen::ID) > views && c.open_slot_name(0) == Some("minecraft:stone")
    });
    staff.command(&mut srv, "invgive Ghost diamond 7");
    staff.sync(&mut srv, 3);
    assert!(queue(&srv).contains("minecraft:diamond 7"), "the give overflowed: {:?}", queue(&srv));

    // Take a stone stack (the pending edit the join must write first), then clear the rest: the
    // live inventory is empty when the target joins.
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "stone on cursor", 3000, |c| c.carried_name() == Some("minecraft:stone"));
    staff.command(&mut srv, "invclear Ghost stone");
    staff.sync(&mut srv, 3);
    // Put the held stone back into the (cleared, re-based) mirror slot 0.
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "stone parked in mirror slot 0", 3000, |c| {
        c.open_slot_name(0) == Some("minecraft:stone") && c.carried_name().is_none()
    });

    let mut ghost = FakeClient::connect(&mut srv, "Ghost");
    assert!(ghost.joined, "Ghost join failed");
    ghost.sync(&mut srv, 3);
    assert_eq!(
        server_item_total(&srv, "Ghost", "minecraft:stone"),
        64,
        "the viewer's pending slot reached the live inventory: {:?}",
        srv.player("Ghost").inventory.slots
    );
    assert_eq!(
        server_item_total(&srv, "Ghost", "minecraft:diamond"),
        7,
        "the queued gift survives the pending write: {:?}",
        srv.player("Ghost").inventory.slots
    );
}

/// A forced playerdata load failure aborts `/invgive` before it mutates storage and leaves the
/// mirror's pending stack intact. A directory at the `.dat` path makes the host's load return EISDIR
/// even as root; restoring the file lets the same pending edit flush on a retry.
#[test]
fn a_failed_offline_mirror_flush_aborts_invgive_and_keeps_the_pending_stack() {
    let Some(mut srv) = boot() else { return };
    let mut staff = FakeClient::connect(&mut srv, "Staff");
    assert!(staff.joined, "join failed");
    grant(
        &mut srv,
        "Staff",
        &[(VIEW_INV, true), (EDIT_INV, true), ("invseeplusplus.give.inventory", true)],
    );
    // No playerdata yet: the mirror starts empty and no `WRITTEN` cache entry exists, so a directory
    // planted at the `.dat` path is the first and only load the flush can do there.
    srv.cmd("give Staff minecraft:gold_ingot 5");
    staff.sync(&mut srv, 3);

    let views = staff.count(wp::OpenScreen::ID);
    staff.command(&mut srv, "invsee Ghost");
    staff.until(&mut srv, "offline view open", 3000, move |c| c.count(wp::OpenScreen::ID) > views);
    // Put the viewer's own gold into mirror slot 0: the pending edit this test protects.
    staff.click_open(&mut srv, 81);
    staff.until(&mut srv, "gold on cursor", 3000, |c| c.carried_name() == Some("minecraft:gold_ingot"));
    staff.click_open(&mut srv, 0);
    staff.until(&mut srv, "gold parked in mirror slot 0", 3000, |c| {
        c.open_slot_name(0) == Some("minecraft:gold_ingot") && c.carried_name().is_none()
    });

    let uuid = offline_uuid("Ghost");
    let path = srv.server.overworld().world.dir.join("players/data").join(format!("{uuid}.dat"));
    std::fs::create_dir_all(path.parent().expect("players/data")).expect("create players/data");
    std::fs::create_dir(&path).expect("force playerdata load to fail with EISDIR");

    staff.chat.clear();
    staff.command(&mut srv, "invgive Ghost diamond 7");
    staff.sync(&mut srv, 3);
    assert!(
        staff.chat.iter().any(|(_, m)| m.contains("Could not save every open InvSee edit")),
        "the sender is told the write aborted: {:?}",
        staff.chat
    );
    assert!(
        staff.chat.iter().all(|(_, m)| !m.contains("Given [minecraft:diamond]")),
        "no success reply for a give that did not run: {:?}",
        staff.chat
    );
    assert_eq!(
        staff.open_slot_name(0),
        Some("minecraft:gold_ingot"),
        "the failed flush did not re-base the shadow over the pending stack"
    );

    std::fs::remove_dir(&path).expect("remove the forced-failure directory");
    staff.chat.clear();
    staff.command(&mut srv, "invgive Ghost diamond 7");
    staff.sync(&mut srv, 3);
    assert!(
        staff.chat.iter().any(|(_, m)| m.contains("Given [minecraft:diamond]")),
        "the pending edit flushes and the give runs on retry: {:?}",
        staff.chat
    );
    staff.close_menu(&mut srv);
    staff.until_server(&mut srv, "offline view closed", 3000, |s| {
        s.players.players.values().any(|p| p.identity.name == "Staff" && p.open_menu.is_none())
    });
    let back = pd_read(&srv, "Ghost");
    assert_eq!(slot_name(&back.inventory[0]), Some("minecraft:gold_ingot"), "the pending stack survived");
    assert_eq!(slot_count(&back.inventory[1]), 7, "the retry delivered the gift exactly once");
}
