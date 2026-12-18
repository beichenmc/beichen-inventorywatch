//! `inventorywatch` — Independent Rust/WASM inventory inspection plugin for BeichenMC.
//!
//! `/invsee <player>` and `/endersee <player>` open the mirror views of `inventorywatch-core`. The
//! `/invgive`, `/endergive`, `/invclear`, `/enderclear`, `/invclone`, and `/enderclone` commands
//! support online and offline targets, plus an overflow queue
//! (`invsee-queue.txt`) delivered on next login.
//!
//! Commands and permission nodes match InvSee++-compatible naming. For an online target the item math
//! matches vanilla `Inventory.add` / matching-clear behaviour.

use std::sync::atomic::{AtomicBool, Ordering};

use beichen_plugin_bindings::bindings;

use beichen_plugin_bindings::bindings::beichenmc::plugin::commands::{CommandSender, SenderKind};
use beichen_plugin_bindings::bindings::beichenmc::plugin::events::{self, Event, EventKind};
use beichen_plugin_bindings::bindings::beichenmc::plugin::types::{ChatTarget, Priority};
use beichen_plugin_bindings::bindings::beichenmc::plugin::{inventory, log, server, storage};
use beichen_plugin_bindings::Guest;
use inventorywatch_core as mirror;
use parking_lot::Mutex;

/// The overflow queue in the plugin's data directory. Legacy lines are `<uuid> <item> <count>`; new
/// lines append ` ender` when the stack belongs to the ender chest, so old queue files still drain.
const QUEUE_FILE: &str = "invsee-queue.txt";

/// Overflow lines whose requeue `append_file` failed after the queue without them was already
/// persisted. They are never delivered (the queue file does not hold them), so dropping them here
/// would lose the items: they stay in memory and every later drain retries the append before it
/// reads the file, so a recovered disk hands them back to the normal join delivery.
static REQUEUE: Mutex<String> = Mutex::new(String::new());

/// Cached emptiness of the overflow queue (`QUEUE_FILE` + `REQUEUE`) so `PlayerJoin` skips
/// `storage::read_file(QUEUE_FILE)` once the queue is known empty. Cleared on every `queue_add`.
static INVGIVE_QUEUE_EMPTY: AtomicBool = AtomicBool::new(false);

const DENIED: &str = "<red>Denied access! You are not allowed to do this.</red>";
const NO_PLAYER: &str = "<red>You must be a player to execute this command!</red>";

/// `(uuid, name)` of the sender when it is a player; `None` for the console.
fn actor_of(sender: &CommandSender) -> Option<(String, String)> {
    match sender.kind {
        SenderKind::Player => Some((sender.player.clone()?, sender.name.clone())),
        SenderKind::Console => None,
    }
}

fn reply(sender: &CommandSender, text: &str) {
    let target = match sender.kind {
        SenderKind::Console => ChatTarget::Console,
        SenderKind::Player => ChatTarget::Player(sender.player.clone().unwrap_or_else(|| sender.name.clone())),
    };
    server::send_chat(&target, &mirror::format_json(text));
}

/// What a command label does, however it was spelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchAction {
    Open,
    Give,
    Clear,
    Clone,
}

/// Every declared label of a command family: the canonical root and each alias
/// (`/isee`, `/inventorysee`, the `i`/`inventory`/`e`/`enderchest` prefixes on
/// give/clear/clone) map to the same action, so dispatch, tab-completion and
/// permissions cannot drift between spellings. Matching is case-insensitive.
fn classify(label: &str) -> Option<(WatchAction, bool)> {
    Some(match label.to_ascii_lowercase().as_str() {
        "invsee" | "inv" | "isee" | "inventorysee" => (WatchAction::Open, false),
        "endersee" | "esee" | "enderchestsee" => (WatchAction::Open, true),
        "invgive" | "igive" | "inventorygive" => (WatchAction::Give, false),
        "endergive" | "egive" | "enderchestgive" => (WatchAction::Give, true),
        "invclear" | "iclear" | "inventoryclear" => (WatchAction::Clear, false),
        "enderclear" | "eclear" | "enderchestclear" => (WatchAction::Clear, true),
        "invclone" | "iclone" | "inventoryclone" => (WatchAction::Clone, false),
        "enderclone" | "eclone" | "enderchestclone" => (WatchAction::Clone, true),
        _ => return None,
    })
}

/// The permission nodes gating a family — the same nodes every alias carries in
/// the manifest — so tab-completion is refused to exactly the senders the
/// command itself refuses.
fn action_nodes(action: WatchAction, ender: bool) -> &'static [&'static str] {
    match (action, ender) {
        (WatchAction::Open, false) => mirror::VIEW_INV,
        (WatchAction::Open, true) => mirror::VIEW_ENDER,
        (WatchAction::Give, false) => mirror::GIVE_INV,
        (WatchAction::Give, true) => mirror::GIVE_ENDER,
        (WatchAction::Clear, false) => mirror::CLEAR_INV,
        (WatchAction::Clear, true) => mirror::CLEAR_ENDER,
        (WatchAction::Clone, false) => mirror::CLONE_INV,
        (WatchAction::Clone, true) => mirror::CLONE_ENDER,
    }
}

/// The `/invsee <username|uuid>` and `/endersee <username|uuid>` body.
fn open_command(sender: &CommandSender, label: &str, args: &[String], ender: bool) {
    let Some((viewer, viewer_name)) = actor_of(sender) else {
        return reply(sender, NO_PLAYER);
    };
    let (view_nodes, edit_nodes, bypass_nodes) = if ender {
        (mirror::VIEW_ENDER, mirror::EDIT_ENDER, mirror::BYPASS_ENDER)
    } else {
        (mirror::VIEW_INV, mirror::EDIT_INV, mirror::BYPASS_INV)
    };
    if !mirror::allowed(&viewer, view_nodes) {
        return reply(sender, DENIED);
    }
    let Some(arg) = args.first() else {
        return reply(sender, &format!("<yellow>Usage:</yellow> <aqua>/{label}</aqua> <white><player></white>"));
    };
    let Some(target) = mirror::resolve_target(arg) else {
        return reply(sender, &format!("<red>Player not found:</red> <white>{arg}</white>"));
    };
    if !ender && target.uuid == viewer {
        return reply(sender, &format!("<red>You cannot use</red> <aqua>/{label}</aqua> <red>on yourself!</red>"));
    }
    // `invseeplusplus.exempt.*` on an online target refuses everyone without the bypass.
    if target.online && mirror::exempted(&target.uuid, ender) && !mirror::allowed(&viewer, bypass_nodes) {
        return reply(sender, &format!("<red><white>{}</white> is exempt from being spectated!</red>", target.name));
    }
    let editable = mirror::allowed(&viewer, edit_nodes);
    if let Err(message) = mirror::open(&viewer, &viewer_name, target, ender, editable) {
        reply(sender, &format!("<red>{message}</red>"));
    }
}

fn parse_amount(raw: Option<&String>) -> Result<i32, &'static str> {
    let Some(s) = raw else {
        return Ok(1);
    };
    match s.parse::<i32>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err("<red>Amount must be a positive integer.</red>"),
    }
}

/// `/invgive <player> <item type> [amount]` and `/endergive <player> <item type> [amount]`.
fn give_command(sender: &CommandSender, label: &str, args: &[String], ender: bool) {
    let actor = actor_of(sender);
    let node = if ender { mirror::GIVE_ENDER } else { mirror::GIVE_INV };
    if actor.as_ref().is_some_and(|(uuid, _)| !mirror::allowed(uuid, node)) {
        return reply(sender, DENIED);
    }
    let (Some(arg), Some(token)) = (args.first(), args.get(1)) else {
        return reply(sender, &format!("<yellow>Usage:</yellow> <aqua>/{label}</aqua> <white><player> <item> [amount]</white>"));
    };
    let count = match parse_amount(args.get(2)) {
        Ok(n) => n,
        Err(msg) => return reply(sender, msg),
    };
    // `<item type>` is a bare or namespaced registry id; the addon takes no component syntax.
    let item = qualified(token);
    let Some(stack) = inventory::make_item(&item, count) else {
        return reply(sender, &format!("<red>Unknown item:</red> <white>{item}</white>"));
    };
    let Some(target) = mirror::resolve_target(arg) else {
        return reply(sender, &format!("<red>Player not found:</red> <white>{arg}</white>"));
    };
    // `invseeplusplus.exempt.*` on an online target refuses everyone without the bypass — the same check
    // `/invsee` and `/endersee` apply.
    if let Some((actor_uuid, _)) = actor.as_ref() {
        let bypass_nodes = if ender { mirror::BYPASS_ENDER } else { mirror::BYPASS_INV };
        if target.online && mirror::exempted(&target.uuid, ender) && !mirror::allowed(actor_uuid, bypass_nodes) {
            return reply(sender, &format!("<red><white>{}</white> is exempt from being spectated!</red>", target.name));
        }
    }
    let leftover = if target.online {
        inventory::add_item_leftover(&target.uuid, &stack, ender)
    } else {
        // An open mirror holds the same playerdata: its pending edits are flushed first and the
        // view re-based on the result (`mirror::edit_offline`), so a gift cannot land in a slot the
        // viewer edited offline — the close/join write would overwrite it — and the viewer sees it
        // arrive. A failed flush aborts the give: its pending stack stays in the mirror.
        match mirror::edit_offline(&target.uuid, ender, || {
            inventory::add_offline_storage(&target.uuid, ender, &stack)
        }) {
            Ok(leftover) => leftover,
            Err(()) => {
                return reply(
                    sender,
                    &format!("<red>Could not save every open InvSee edit for</red> <white>{}</white><red>; the command did not run.</red>", target.name),
                );
            }
        }
    };
    let queued = match leftover {
        Some(left) => {
            let n = inventory::item_count(&left);
            queue_add(&target.uuid, &item, n, ender);
            n
        }
        None => 0,
    };
    reply(sender, &format!("<green>Given</green> <aqua>[{item}]</aqua> <gray>({count})</gray> <green>to</green> <white>{}</white>", target.name));
    if queued > 0 {
        reply(sender, &format!("<yellow>Queued</yellow> <white>{queued}</white> <yellow>for next login.</yellow>"));
    }
}

/// `/invclone <from> [to]` and `/enderclone <from> [to]`.
fn clone_command(sender: &CommandSender, label: &str, args: &[String], ender: bool) {
    let actor = actor_of(sender);
    let node = if ender { mirror::CLONE_ENDER } else { mirror::CLONE_INV };
    if actor.as_ref().is_some_and(|(uuid, _)| !mirror::allowed(uuid, node)) {
        return reply(sender, DENIED);
    }
    let Some(from_arg) = args.first() else {
        return reply(sender, &format!("<yellow>Usage:</yellow> <aqua>/{label}</aqua> <white><source> [target]</white>"));
    };
    let to_arg = match args.get(1) {
        Some(arg) => arg.as_str(),
        None => match actor.as_ref() {
            Some((uuid, _)) => uuid.as_str(),
            None => {
                return reply(sender, &format!("<yellow>Usage:</yellow> <aqua>/{label}</aqua> <white><source> <target></white>"));
            }
        },
    };
    let Some(source) = mirror::resolve_target(from_arg) else {
        return reply(sender, &format!("<red>Player not found:</red> <white>{from_arg}</white>"));
    };
    let Some(dest) = mirror::resolve_target(to_arg) else {
        return reply(sender, &format!("<red>Player not found:</red> <white>{to_arg}</white>"));
    };
    if source.uuid == dest.uuid {
        return reply(sender, "<red>Source and target cannot be the same player.</red>");
    }
    if let Some((actor_uuid, _)) = actor.as_ref() {
        let bypass_nodes = if ender { mirror::BYPASS_ENDER } else { mirror::BYPASS_INV };
        for t in [&source, &dest] {
            if t.online && mirror::exempted(&t.uuid, ender) && !mirror::allowed(actor_uuid, bypass_nodes) {
                return reply(sender, &format!("<red><white>{}</white> is exempt from being spectated!</red>", t.name));
            }
        }
    }
    match mirror::clone_storage(&source, &dest, ender) {
        Ok(()) => {
            let kind = if ender { "ender chest" } else { "inventory" };
            reply(sender, &format!("<green>Cloned</green> <aqua>{}</aqua><gray>'s {kind} to</gray> <white>{}</white><green>.</green>", source.name, dest.name));
        }
        Err(msg) => reply(sender, &format!("<red>{msg}</red>")),
    }
}

/// `/invclear <player> [item type]` and `/enderclear <player> [item type]`.
fn clear_command(sender: &CommandSender, label: &str, args: &[String], ender: bool) {
    let actor = actor_of(sender);
    let node = if ender { mirror::CLEAR_ENDER } else { mirror::CLEAR_INV };
    if actor.as_ref().is_some_and(|(uuid, _)| !mirror::allowed(uuid, node)) {
        return reply(sender, DENIED);
    }
    let Some(arg) = args.first() else {
        return reply(sender, &format!("<yellow>Usage:</yellow> <aqua>/{label}</aqua> <white><player> [item]</white>"));
    };
    let filter = args.get(1).map(|token| qualified(token));
    let Some(target) = mirror::resolve_target(arg) else {
        return reply(sender, &format!("<red>Player not found:</red> <white>{arg}</white>"));
    };
    // `invseeplusplus.exempt.*` on an online target refuses everyone without the bypass, as in `give_command`.
    if let Some((actor_uuid, _)) = actor.as_ref() {
        let bypass_nodes = if ender { mirror::BYPASS_ENDER } else { mirror::BYPASS_INV };
        if target.online && mirror::exempted(&target.uuid, ender) && !mirror::allowed(actor_uuid, bypass_nodes) {
            return reply(sender, &format!("<red><white>{}</white> is exempt from being spectated!</red>", target.name));
        }
    }
    let removed = match clear_storage(&target, ender, filter.as_deref()) {
        Ok(removed) => removed,
        Err(ClearError::FlushFailed) => {
            return reply(
                sender,
                &format!("<red>Could not save every open InvSee edit for</red> <white>{}</white><red>; the command did not run.</red>", target.name),
            );
        }
        Err(ClearError::WriteFailed) => {
            return reply(sender, &format!("<red>Could not write offline storage for</red> <white>{}</white><red>.</red>", target.name));
        }
    };
    // Vanilla `ClearCommand` wording (`commands.clear.success.single` / `.multiple`).
    if filter.is_some() {
        reply(sender, &format!("<green>Removed</green> <aqua>{removed}</aqua> <green>matching items from player</green> <white>{}</white>", target.name));
    } else {
        reply(sender, &format!("<green>Removed</green> <aqua>{removed}</aqua> <green>items from player</green> <white>{}</white>", target.name));
    }
}

/// `minecraft:` for a bare registry id.
fn qualified(token: &str) -> String {
    if token.contains(':') { token.to_string() } else { format!("minecraft:{token}") }
}

/// Empty every stack of `slots` that matches `filter` (any stack when `None`); returns the removed count.
fn clear_slots(slots: &mut [Vec<u8>], filter: Option<&str>) -> i32 {
    let mut removed = 0;
    for slot in slots.iter_mut() {
        if slot.is_empty() || filter.is_some_and(|f| inventory::item_id(slot) != f) {
            continue;
        }
        removed += inventory::item_count(slot);
        slot.clear();
    }
    removed
}

enum ClearError {
    FlushFailed,
    WriteFailed,
}

/// Clear the matching stacks of the target's inventory (container, armour and offhand, as the mirror
/// shows them) or ender chest, online or offline. Returns the removed count, or an error when an
/// offline mirror could not flush its pending edits or the offline storage write failed.
fn clear_storage(target: &mirror::Target, ender: bool, filter: Option<&str>) -> Result<i32, ClearError> {
    if !target.online {
        // Same single-writer rule as `/invgive`: flush the open mirrors' pending edits first and
        // re-base them on what the clear left, so a pending slot cannot restore a cleared stack (or
        // the mirror keep showing one the viewer would take a second copy of).
        let (removed, saved) = mirror::edit_offline(&target.uuid, ender, || {
            let mut slots = inventory::offline_storage(&target.uuid, ender);
            let removed = clear_slots(&mut slots, filter);
            let saved = removed == 0 || inventory::set_offline_storage(&target.uuid, ender, &slots);
            (removed, saved)
        })
        .map_err(|()| ClearError::FlushFailed)?;
        return if saved { Ok(removed) } else { Err(ClearError::WriteFailed) };
    }
    if ender {
        let mut slots = inventory::ender_chest(&target.uuid);
        let removed = clear_slots(&mut slots, filter);
        if removed > 0 {
            inventory::set_ender_chest(&target.uuid, &slots);
        }
        return Ok(removed);
    }
    let mut all = inventory::get_contents(&target.uuid);
    let mut removed = 0;
    for view in 0..mirror::INV_VIEW_LEN {
        let wire = mirror::wire_of_view(view);
        if let Some(slot) = all.get_mut(wire) {
            removed += clear_slots(std::slice::from_mut(slot), filter);
        }
    }
    if removed > 0 {
        inventory::set_contents(&target.uuid, &all);
    }
    Ok(removed)
}

/// Append one overflow stack to the queue, falling back to the in-memory requeue buffer if the
/// file append fails so the overflow items are retried on the next join instead of lost.
fn queue_add_with(
    line: &str,
    requeue: &mut String,
    append: impl FnOnce(&str) -> Result<(), ()>,
) {
    if append(line).is_err() {
        requeue.push_str(line);
    }
}

/// Append one overflow stack to the queue.
fn queue_add(uuid: &str, item: &str, count: i32, ender: bool) {
    if count <= 0 {
        return;
    }
    let line = queue_line(uuid, item, count, ender);
    let mut requeue = REQUEUE.lock().clone();
    queue_add_with(&line, &mut requeue, |text| match storage::append_file(QUEUE_FILE, text.as_bytes()) {
        Ok(()) => Ok(()),
        Err(e) => {
            log::log(
                log::Level::Warn,
                &format!("invsee: cannot queue {item} for {uuid}; kept in memory for next drain: {e}"),
            );
            Err(())
        }
    });
    *REQUEUE.lock() = requeue;
    INVGIVE_QUEUE_EMPTY.store(false, Ordering::Relaxed);
}

/// One persisted stack. The optional destination keeps three-field legacy lines readable.
fn queue_line(uuid: &str, item: &str, count: i32, ender: bool) -> String {
    if ender {
        format!("{uuid} {item} {count} ender\n")
    } else {
        format!("{uuid} {item} {count}\n")
    }
}

/// Persist the queue text `rest` (`""` = no queue left) before any stack is delivered. False when it
/// could not be written: nothing is delivered then, and the stacks stay queued for the next login.
fn persist_queue(rest: &str) -> bool {
    if rest.is_empty() {
        // The file existed (it was just read), so `false` here means the delete failed.
        return storage::remove_file(QUEUE_FILE);
    }
    match storage::write_file(QUEUE_FILE, rest.as_bytes()) {
        Ok(()) => true,
        Err(e) => {
            log::log(log::Level::Warn, &format!("invsee: {QUEUE_FILE} write failed: {e}"));
            false
        }
    }
}

/// Add one queued stack to the player's selected storage; the count that did not fit comes back.
/// `Player.addAdditionalSaveData` persists `Inventory` and `EnderItems` separately
/// (`Player`).
fn deliver_stack(uuid: &str, item: &str, count: i32, ender: bool) -> i32 {
    let Some(stack) = inventory::make_item(item, count) else {
        log::log(log::Level::Warn, &format!("invsee: queued item {item} for {uuid} is unknown; dropped"));
        return 0;
    };
    inventory::add_item_leftover(uuid, &stack, ender).map_or(0, |left| inventory::item_count(&left))
}

/// The join drain over the queue text `text`. The stacks of `uuid` leave the queue, and the queue
/// without them is persisted through `persist`, before `deliver` runs: a failed write delivers nothing,
/// and a later join cannot hand the same stack out twice. Returns the overflow lines to queue again
/// (empty when everything fit). Other players' lines are kept verbatim.
fn drain(text: &str, uuid: &str, persist: impl FnOnce(&str) -> bool, mut deliver: impl FnMut(&str, i32, bool) -> i32) -> String {
    let mut others = Vec::new();
    let mut stacks = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut parts = line.split_whitespace();
        let (Some(owner), Some(item), Some(count)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if owner != uuid {
            others.push(line.to_string());
        } else if let Ok(count) = count.parse::<i32>() {
            stacks.push((item.to_string(), count.max(1), parts.next() == Some("ender")));
        }
    }
    if stacks.is_empty() {
        return String::new();
    }
    let rest = if others.is_empty() { String::new() } else { others.join("\n") + "\n" };
    if !persist(&rest) {
        return String::new();
    }
    let mut overflow = String::new();
    for (item, count, ender) in stacks {
        let left = deliver(&item, count, ender);
        if left > 0 {
            overflow.push_str(&queue_line(uuid, &item, left, ender));
        }
    }
    overflow
}

/// One drain over the queue, parameterized over the storage calls so the failure ordering is
/// testable. `requeue` holds the lines a failed requeue append kept back across drains. A stack is
/// always in exactly one place: the file, the player's inventory, or `requeue` — before the fix a
/// failed requeue append dropped the line after the queue without it was already persisted, losing
/// the items. The retry runs before the file is read, so recovered storage delivers the kept-back
/// lines through this drain's ordinary path.
///
/// Returns `true` when both the queue file and `requeue` are confirmed empty after this drain.
fn drain_with(
    uuid: &str,
    requeue: &mut String,
    mut append: impl FnMut(&str) -> Result<(), ()>,
    read_file: impl FnOnce() -> Option<String>,
    persist: impl FnOnce(&str) -> bool,
    deliver: impl FnMut(&str, i32, bool) -> i32,
) -> bool {
    if !requeue.is_empty() && append(requeue).is_ok() {
        requeue.clear();
    }
    let Some(text) = read_file() else {
        return requeue.is_empty();
    };
    let mut persist_called = false;
    let mut persisted_empty = false;
    let overflow = drain(
        &text,
        uuid,
        |rest| {
            persist_called = true;
            let ok = persist(rest);
            if ok && rest.is_empty() {
                persisted_empty = true;
            }
            ok
        },
        deliver,
    );
    if overflow.is_empty() {
        if !requeue.is_empty() {
            return false;
        }
        if persist_called {
            return persisted_empty;
        }
        return !text.lines().any(|l| {
            let mut parts = l.trim().split_whitespace();
            parts.next().is_some() && parts.next().is_some() && parts.next().is_some()
        });
    }
    if append(&overflow).is_err() {
        // The queue without these stacks is already persisted, so dropping the lines here loses
        // items. Keep them in memory: the next drain retries the append before reading the file.
        requeue.push_str(&overflow);
    }
    false
}

/// `PlayerJoin`: hand the joining player their queued stacks; what still does not fit stays queued.
fn drain_queue(uuid: &str) {
    if INVGIVE_QUEUE_EMPTY.load(Ordering::Relaxed) {
        return;
    }
    // Work on a copy of the memory requeue and write the outcome back at the end: the storage calls
    // can re-enter the guest, and this mutex is not reentrant.
    let mut requeue = REQUEUE.lock().clone();
    let append = |lines: &str| match storage::append_file(QUEUE_FILE, lines.as_bytes()) {
        Ok(()) => Ok(()),
        Err(e) => {
            log::log(log::Level::Warn, &format!("invsee: cannot write {QUEUE_FILE} for {uuid}; items are kept for the next drain: {e}"));
            Err(())
        }
    };
    let empty = drain_with(
        uuid,
        &mut requeue,
        append,
        || storage::read_file(QUEUE_FILE).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
        persist_queue,
        |item, count, ender| deliver_stack(uuid, item, count, ender),
    );
    let now_empty = empty && requeue.is_empty();
    *REQUEUE.lock() = requeue;
    INVGIVE_QUEUE_EMPTY.store(now_empty, Ordering::Relaxed);
}

struct InventoryWatch;

impl Guest for InventoryWatch {
    fn on_enable() {
        events::register(EventKind::PlayerJoin, Priority::Normal, false);
        mirror::register_handlers();
    }

    fn on_event(_handler: u32, event: Event) -> Event {
        match event {
            Event::PlayerJoin(e) => {
                // The mirror first: its pending offline edits are written through before the login
                // delivery (`switch_to_live`), so a queued stack lands in a slot the viewer left
                // free instead of being overwritten by the pending slot right after. A drain first
                // wrote the stack into the live inventory and the switch clobbered it — the queue
                // had already dropped it, so the stack was gone.
                mirror::target_joined(&e.player);
                drain_queue(&e.player);
                Event::PlayerJoin(e)
            }
            Event::GuiClick(mut e) => {
                mirror::on_gui_click(&mut e);
                Event::GuiClick(e)
            }
            Event::GuiClickApplied(e) => {
                mirror::on_gui_click_applied(&e);
                Event::GuiClickApplied(e)
            }
            Event::MenuClose(e) => {
                mirror::on_menu_close(&e);
                Event::MenuClose(e)
            }
            Event::PlayerQuit(e) => {
                mirror::on_player_quit(&e.player);
                Event::PlayerQuit(e)
            }
            Event::InventoryDrag(mut e) => {
                mirror::on_inventory_drag(&mut e);
                Event::InventoryDrag(e)
            }
            Event::InventoryChanged(e) => {
                mirror::on_inventory_changed(&e);
                Event::InventoryChanged(e)
            }
            Event::EnderChestChanged(e) => {
                mirror::on_ender_chest_changed(&e);
                Event::EnderChestChanged(e)
            }
            other => other,
        }
    }

    fn on_command(sender: CommandSender, name: String, args: Vec<String>) -> bool {
        let label = name.to_ascii_lowercase();
        let Some((action, ender)) = classify(&label) else {
            return false;
        };
        match action {
            WatchAction::Open => open_command(&sender, &label, &args, ender),
            WatchAction::Give => give_command(&sender, &label, &args, ender),
            WatchAction::Clear => clear_command(&sender, &label, &args, ender),
            WatchAction::Clone => clone_command(&sender, &label, &args, ender),
        }
        true
    }

    fn on_tab_complete(sender: CommandSender, label: String, args: Vec<String>) -> Vec<String> {
        let label = label.to_ascii_lowercase();
        let Some((action, ender)) = classify(&label) else {
            return Vec::new();
        };
        // Denied senders get no suggestions: the same nodes the command itself
        // checks, for every spelling of the command. The console may complete.
        if matches!(sender.kind, SenderKind::Player) {
            let Some((uuid, _)) = actor_of(&sender) else {
                return Vec::new();
            };
            if !mirror::allowed(&uuid, action_nodes(action, ender)) {
                return Vec::new();
            }
        }
        let Some(typed) = args.last() else {
            return Vec::new();
        };
        let wants_player = match action {
            WatchAction::Clone => args.len() == 1 || args.len() == 2,
            _ => args.len() == 1,
        };
        if !wants_player {
            return Vec::new();
        }
        let prefix = typed.to_ascii_lowercase();
        server::online_players()
            .into_iter()
            .map(|info| info.name)
            .filter(|name| name.to_ascii_lowercase().starts_with(&prefix))
            .collect()
    }

    fn on_task(_task: u32) {}

    fn on_disable() {
        mirror::flush_on_disable();
    }
}

bindings::export!(InventoryWatch with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const ME: &str = "00000000-0000-0000-0000-00000000000a";
    const OTHER: &str = "00000000-0000-0000-0000-00000000000b";

    #[test]
    fn failed_persist_delivers_nothing() {
        let delivered = Cell::new(0);
        let overflow = drain(
            &format!("{ME} minecraft:stone 64\n"),
            ME,
            |_| false,
            |_, _, _| {
                delivered.set(delivered.get() + 1);
                0
            },
        );
        assert_eq!(delivered.get(), 0, "a stack must not reach the player when the queue cannot be saved");
        assert!(overflow.is_empty());
    }

    #[test]
    fn persisted_queue_keeps_other_players_and_drops_the_delivered_stack() {
        let persisted = RefCell::new(None);
        let text = format!("{OTHER} minecraft:dirt 3\n{ME} minecraft:stone 64\n");
        let overflow = drain(
            &text,
            ME,
            |rest| {
                *persisted.borrow_mut() = Some(rest.to_string());
                true
            },
            |_, _, _| 0,
        );
        assert!(overflow.is_empty());
        assert_eq!(persisted.borrow().as_deref(), Some(format!("{OTHER} minecraft:dirt 3\n").as_str()));
    }

    #[test]
    fn a_second_join_after_delivery_hands_out_nothing_again() {
        let queue = RefCell::new(format!("{ME} minecraft:stone 64\n"));
        let mut deliveries = Vec::new();
        for _ in 0..2 {
            let text = queue.borrow().clone();
            let overflow = drain(
                &text,
                ME,
                |rest| {
                    *queue.borrow_mut() = rest.to_string();
                    true
                },
                |item, count, ender| {
                    deliveries.push((item.to_string(), count, ender));
                    0
                },
            );
            assert!(overflow.is_empty());
        }
        assert_eq!(deliveries, vec![("minecraft:stone".to_string(), 64, false)], "the legacy stack is handed out once");
    }

    #[test]
    fn overflow_is_queued_again_for_the_same_player() {
        let overflow = drain(&format!("{ME} minecraft:stone 64\n"), ME, |_| true, |_, _, _| 5);
        assert_eq!(overflow, format!("{ME} minecraft:stone 5\n"));
    }

    /// The requeue failure this guards against: the queue without the overflowed stack is already
    /// persisted when the requeue append fails. Dropping the line there loses the items for good.
    /// `drain_with` keeps them in memory, and a later drain retries the append BEFORE it reads the
    /// file, so a recovered disk delivers them once — never twice, never never.
    #[test]
    fn a_failed_requeue_append_keeps_the_items_and_the_next_drain_delivers_them_once() {
        // The queue file on disk; `appends_fail` models the disk being down for appends while the
        // persist (the delete/write of the shorter queue) still succeeds — the dangerous order.
        let file = RefCell::new(format!("{ME} minecraft:stone 70\n"));
        let appends_fail = Cell::new(false);
        let requeue = RefCell::new(String::new());
        let deliveries = RefCell::new(Vec::<(String, i32, bool)>::new());

        let run = |leftover: i32| {
            drain_with(
                ME,
                &mut requeue.borrow_mut(),
                |lines: &str| {
                    if appends_fail.get() {
                        Err(())
                    } else {
                        file.borrow_mut().push_str(lines);
                        Ok(())
                    }
                },
                || Some(file.borrow().clone()),
                |rest| {
                    if rest.is_empty() {
                        file.borrow_mut().clear();
                    } else {
                        *file.borrow_mut() = rest.to_string();
                    }
                    true
                },
                |item, count, ender| {
                    deliveries.borrow_mut().push((item.to_string(), count, ender));
                    leftover
                },
            );
        };

        // Join 1: 64 of the 70 fit, 6 overflow — and the requeue append fails. Before the fix the
        // 6 were lost here: the queue file no longer holds them and the memory copy was dropped.
        appends_fail.set(true);
        run(6);
        assert_eq!(deliveries.borrow().len(), 1, "the 70-stack was offered once");
        assert!(file.borrow().is_empty(), "the queue without the delivered stack is persisted");
        assert_eq!(
            requeue.borrow().as_str(),
            format!("{ME} minecraft:stone 6\n").as_str(),
            "the overflowed 6 are kept in memory, not dropped"
        );

        // Join 2 with the disk still down and nothing new in the file: nothing is delivered, the
        // retry fails, the lines stay in memory.
        run(6);
        assert_eq!(deliveries.borrow().len(), 1, "the retry never delivers");
        assert_eq!(
            requeue.borrow().as_str(),
            format!("{ME} minecraft:stone 6\n").as_str(),
            "a failed retry keeps the lines"
        );

        // Join 3, disk recovered: the retry appends before the file is read, so the 6 go through
        // the ordinary path and are delivered exactly once.
        appends_fail.set(false);
        run(0);
        let sixes = deliveries.borrow().iter().filter(|(_, count, _)| *count == 6).count();
        assert_eq!(sixes, 1, "the kept-back stack is delivered exactly once: {:?}", deliveries.borrow());
        assert!(requeue.borrow().is_empty(), "a successful retry clears the memory copy");
        assert!(file.borrow().is_empty(), "nothing stays queued once everything fits");
    }

    #[test]
    fn legacy_queue_lines_deliver_to_the_main_inventory() {
        let delivered = RefCell::new(Vec::new());
        let overflow = drain(
            &format!("{ME} minecraft:stone 64\n"),
            ME,
            |_| true,
            |item, count, ender| {
                delivered.borrow_mut().push((item.to_string(), count, ender));
                0
            },
        );
        assert!(overflow.is_empty());
        assert_eq!(*delivered.borrow(), vec![("minecraft:stone".to_string(), 64, false)]);
    }

    #[test]
    fn ender_queue_lines_keep_their_destination_through_overflow() {
        let delivered = RefCell::new(Vec::new());
        let overflow = drain(
            &format!("{ME} minecraft:diamond 70 ender\n"),
            ME,
            |_| true,
            |item, count, ender| {
                delivered.borrow_mut().push((item.to_string(), count, ender));
                6
            },
        );
        assert_eq!(*delivered.borrow(), vec![("minecraft:diamond".to_string(), 70, true)]);
        assert_eq!(overflow, format!("{ME} minecraft:diamond 6 ender\n"));
    }

    #[test]
    fn another_players_ender_queue_line_survives_verbatim() {
        let persisted = RefCell::new(String::new());
        let text = format!("{OTHER} minecraft:diamond 9 ender\n{ME} minecraft:stone 2\n");
        let overflow = drain(
            &text,
            ME,
            |rest| {
                *persisted.borrow_mut() = rest.to_string();
                true
            },
            |_, _, _| 0,
        );
        assert!(overflow.is_empty());
        assert_eq!(persisted.borrow().as_str(), format!("{OTHER} minecraft:diamond 9 ender\n").as_str());
    }

    #[test]
    fn drain_with_reports_emptiness_accurately() {
        let mut req = String::new();
        // Missing file + empty requeue -> confirmed empty.
        assert!(drain_with(ME, &mut req, |_| Ok(()), || None, |_| true, |_, _, _| 0));
        // Another player's line remains -> NOT empty.
        assert!(!drain_with(
            ME,
            &mut req,
            |_| Ok(()),
            || Some(format!("{OTHER} minecraft:dirt 1\n")),
            |_| true,
            |_, _, _| 0,
        ));
        // Last line delivered and persisted empty -> confirmed empty.
        assert!(drain_with(
            ME,
            &mut req,
            |_| Ok(()),
            || Some(format!("{ME} minecraft:stone 1\n")),
            |rest| rest.is_empty(),
            |_, _, _| 0,
        ));
        // Persist failed -> NOT empty.
        assert!(!drain_with(
            ME,
            &mut req,
            |_| Ok(()),
            || Some(format!("{ME} minecraft:stone 1\n")),
            |_| false,
            |_, _, _| 0,
        ));
        // Overflow requeued -> NOT empty.
        assert!(!drain_with(
            ME,
            &mut req,
            |_| Ok(()),
            || Some(format!("{ME} minecraft:stone 64\n")),
            |_| true,
            |_, _, _| 4,
        ));
    }

    /// Every alias must dispatch to the same action (and ender flag) as its
    /// canonical root, whatever the case — `/isee` is `/invsee`, `/egive` is
    /// `/endergive`, and so on. A spelling missing here would fall through
    /// `on_command` unhandled even if the manifest declared it.
    #[test]
    fn every_alias_classifies_like_its_canonical_root() {
        let families: &[(&[&str], WatchAction, bool)] = &[
            (&["invsee", "inv", "isee", "inventorysee"], WatchAction::Open, false),
            (&["endersee", "esee", "enderchestsee"], WatchAction::Open, true),
            (&["invgive", "igive", "inventorygive"], WatchAction::Give, false),
            (&["endergive", "egive", "enderchestgive"], WatchAction::Give, true),
            (&["invclear", "iclear", "inventoryclear"], WatchAction::Clear, false),
            (&["enderclear", "eclear", "enderchestclear"], WatchAction::Clear, true),
            (&["invclone", "iclone", "inventoryclone"], WatchAction::Clone, false),
            (&["enderclone", "eclone", "enderchestclone"], WatchAction::Clone, true),
        ];
        for (labels, action, ender) in families {
            for label in *labels {
                assert_eq!(classify(label), Some((*action, *ender)), "{label}");
                assert_eq!(
                    classify(&label.to_ascii_uppercase()),
                    Some((*action, *ender)),
                    "{label} in upper case"
                );
            }
        }
        // Near-misses are not commands: a bare prefix must not open anything.
        for label in ["i", "e", "inventory", "enderchest", "invsee2", "invse", ""] {
            assert_eq!(classify(label), None, "{label:?}");
        }
    }

    /// Tab-completion gates on the same nodes as execution, per family: an
    /// alias must not widen or narrow who may complete. `action_nodes` is the
    /// single mapping both paths read, so pinning it pins both.
    #[test]
    fn action_nodes_match_the_command_permission_nodes() {
        assert_eq!(action_nodes(WatchAction::Open, false), mirror::VIEW_INV);
        assert_eq!(action_nodes(WatchAction::Open, true), mirror::VIEW_ENDER);
        assert_eq!(action_nodes(WatchAction::Give, false), mirror::GIVE_INV);
        assert_eq!(action_nodes(WatchAction::Give, true), mirror::GIVE_ENDER);
        assert_eq!(action_nodes(WatchAction::Clear, false), mirror::CLEAR_INV);
        assert_eq!(action_nodes(WatchAction::Clear, true), mirror::CLEAR_ENDER);
        assert_eq!(action_nodes(WatchAction::Clone, false), mirror::CLONE_INV);
        assert_eq!(action_nodes(WatchAction::Clone, true), mirror::CLONE_ENDER);
    }

    #[test]
    fn failed_queue_add_keeps_items_in_requeue_for_next_drain() {
        let mut req = String::new();
        let file = RefCell::new(String::new());
        let line = queue_line(ME, "minecraft:diamond", 12, true);
        queue_add_with(&line, &mut req, |_| Err(()));
        assert_eq!(req, line);

        let delivered = RefCell::new(Vec::new());
        let empty = drain_with(
            ME,
            &mut req,
            |lines| {
                file.borrow_mut().push_str(lines);
                Ok(())
            },
            || Some(file.borrow().clone()),
            |rest| {
                *file.borrow_mut() = rest.to_string();
                true
            },
            |item, count, ender| {
                delivered.borrow_mut().push((item.to_string(), count, ender));
                0
            },
        );
        assert!(empty);
        assert!(req.is_empty());
        assert_eq!(*delivered.borrow(), vec![("minecraft:diamond".to_string(), 12, true)]);
    }

    #[test]
    fn parse_amount_validates_positive_integers() {
        assert_eq!(parse_amount(None), Ok(1));
        assert_eq!(parse_amount(Some(&"16".to_string())), Ok(16));
        assert!(parse_amount(Some(&"0".to_string())).is_err());
        assert!(parse_amount(Some(&"-3".to_string())).is_err());
        assert!(parse_amount(Some(&"abc".to_string())).is_err());
    }
}
