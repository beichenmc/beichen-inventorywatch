//! Live and offline inventory / ender-chest mirror views as a WASM guest library shared by the
//! `inventorywatch` guest (`/invsee`, `/endersee`) and the UHC guest (spectator camera view).
//!
//! A viewer opens a `generic_9x6` (inventory) or `generic_9x3` (ender chest) free GUI whose top grid
//! mirrors another player's storage. The mirror is live both ways:
//! - target → viewer: `inventory-changed` / `ender-chest-changed` (per tick, only while a view is open)
//!   update the viewer's grid slot by slot;
//! - viewer → target: an allowed click runs the click engine, then `gui-click-applied` hands the guest
//!   the grid, and the changed slots are written to the target (live while it is online; on close
//!   while it is offline, as the host did).
//!   An offline target's mirror is a copy: the viewer's offline edits are written into the target's
//!   live inventory when it joins, before the joining player can act ([`target_joined`]), and the view
//!   then switches to its live storage. A viewer's change to a slot the target changed since
//!   the viewer last saw it is dropped, and the click on it is refused.
//!
//! One writer per `(target, ender)` in this guest's map: an offline storage has a single editable
//! mirror. [`open`] refuses a second view while the target is offline, and a target's quit closes
//! every mirror of it but one (the earliest-opened editable view, else the earliest-opened), so two
//! live mirrors cannot both keep the pre-quit copy of one playerdata stack and extract it twice.
//!
//! A read-only view (no `edit` node) cancels every click that could reach the mirror, so its grid
//! never changes; own-slot pickup, swap and throw stay usable.
//!
//! An external offline write from the same guest (`/invgive`, `/invclear`) goes through
//! [`edit_offline`]: the open mirrors of that `(target, ender)` storage flush their pending edits
//! first, and are re-based on what the write left, so the two writers cannot overwrite each other.
//!
//! A write from *another* guest (an inventory rollback replacing the target's playerdata while a
//! mirror is open) has no such handshake. Each view therefore keeps a `base` snapshot — the storage
//! as last agreed — beside its `shadow`: an offline edit batch first three-way-rebases the mirror
//! against the storage as it now stands ([`rebase_offline_shadow`]), and every flush (join, close,
//! pre-edit) writes only pending slots the outside world has not changed since `base`
//! ([`flushable_slots`]). A slot changed both here and outside is a conflict: the outside value
//! stands, the viewer's pending edit for it is dropped, and the viewer is told — pending edits
//! never silently overwrite replaced data, and a stack the outside restored is not written over
//! with the empty slot the viewer took it from. The same three-way check runs *before* an
//! accepted click can touch a pending slot ([`target_moved`], [`mirror_diverged`],
//! [`cancels_drag`]): a click the engine has already run on — a deposit, a swap, a shift-click,
//! a drag — cannot be undone by dropping its slot afterwards, because the engine has moved the
//! viewer's cursor stack with it. A pending slot the outside world changed since `base` is
//! therefore settled before the engine runs and the click refused one-shot (the host resyncs
//! the untouched cursor with the redrawn grid); a pending slot the outside world converged on
//! (`current == shadow`) is re-based on that agreed value so the click inverts cleanly.
//!
//! Layout (InvSee++-compatible 6-row grid): mirror slots 0..=35 are the container slots (hotbar
//! first, `Inventory.items` order), 36..=39 the armour boots→helmet, 40 the offhand, 41..=53 locked
//! padding. The ender view mirrors the 27 `EnderItems` slots. `get-contents` is in wire order (hotbar
//! at 36..=44, armour 5..=8, offhand 45); [`wire_of_view`] and [`view_of_wire`] convert.
//!
//! Permissions: [`allowed`] takes the first explicit verdict over a node list, else ops (default op);
//! an exemption is an explicit `true` verdict on an online target.
//!
//! Audit: every close appends `<ts> <viewer> <target> <changed-slots>` to [`LOG_FILE`] in the invsee
//! plugin's data directory (`-` for a view-only session).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};

use beichen_plugin_bindings::bindings::beichenmc::plugin::events::{
    self, EnderChestChangedEvent, EventKind, GuiClickAppliedEvent, GuiClickEvent, GuiClickResult, InventoryChangedEvent,
    GuiKind, InventoryDragEvent, InventorySlotChange, MenuCloseEvent,
};
use beichen_plugin_bindings::bindings::beichenmc::plugin::gui::{self, GuiSlot, GuiSlotKind};
use beichen_plugin_bindings::bindings::beichenmc::plugin::types::{ChatTarget, GuiItem, Priority};
use beichen_plugin_bindings::bindings::beichenmc::plugin::{clock, inventory, log, player, server, storage};
use beichen_plugin_bindings::bindings::gui_context;
use parking_lot::Mutex;

/// The audit file in the invsee plugin's data directory.
pub const LOG_FILE: &str = "invsee.log";

/// `/invsee` view gate (also `invseeplusplus.view` and `invseeplusplus.*`).
pub const VIEW_INV: &[&str] = &["invseeplusplus.invsee.view", "invseeplusplus.view"];
/// Live-edit gate for the inventory mirror.
pub const EDIT_INV: &[&str] = &["invseeplusplus.invsee.edit", "invseeplusplus.edit"];
/// `/endersee` view gate.
pub const VIEW_ENDER: &[&str] = &["invseeplusplus.endersee.view", "invseeplusplus.view"];
/// Live-edit gate for the ender-chest mirror.
pub const EDIT_ENDER: &[&str] = &["invseeplusplus.endersee.edit", "invseeplusplus.edit"];
/// Target-side opt-out (never spectatable), and the viewer-side bypass of it.
pub const EXEMPT_INV: &[&str] = &["invseeplusplus.exempt.invsee", "invseeplusplus.exempt"];
pub const EXEMPT_ENDER: &[&str] = &["invseeplusplus.exempt.endersee", "invseeplusplus.exempt"];
pub const BYPASS_INV: &[&str] = &["invseeplusplus.bypass-exempt.invsee", "invseeplusplus.bypass-exempt"];
pub const BYPASS_ENDER: &[&str] = &["invseeplusplus.bypass-exempt.endersee", "invseeplusplus.bypass-exempt"];
/// Give and clear addon permission nodes (`/invgive`, `/endergive`, `/invclear`, `/enderclear`).
pub const GIVE_INV: &[&str] = &["invseeplusplus.give.inventory"];
pub const GIVE_ENDER: &[&str] = &["invseeplusplus.give.enderchest"];
pub const CLEAR_INV: &[&str] = &["invseeplusplus.clear.inventory"];
pub const CLEAR_ENDER: &[&str] = &["invseeplusplus.clear.enderchest"];
/// Clone addon permission nodes (`/invclone`, `/enderclone`).
pub const CLONE_INV: &[&str] = &["invseeplusplus.clone.inventory"];
pub const CLONE_ENDER: &[&str] = &["invseeplusplus.clone.enderchest"];

/// Mirrored slots of the inventory view: 36 container + 4 armour + offhand.
pub const INV_VIEW_LEN: usize = 41;
/// Mirrored slots of the ender view (`PlayerEnderChestContainer.SLOTS`).
pub const ENDER_VIEW_LEN: usize = 27;

/// Click types (`ClickType` ordinals, as the `gui-click` event carries them).
const CLICK_PICKUP: i32 = 0;
const CLICK_QUICK_MOVE: i32 = 1;
const CLICK_SWAP: i32 = 2;
const CLICK_THROW: i32 = 4;
const CLICK_QUICK_CRAFT: i32 = 5;
const CLICK_PICKUP_ALL: i32 = 6;

/// Who a view mirrors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// Hyphenated lowercase UUID.
    pub uuid: String,
    pub name: String,
    /// Last observed presence. Join/quit events update it; edit and flush paths check the host's
    /// current player list instead of trusting this snapshot.
    pub online: bool,
}

struct View {
    instance: u64,
    /// Open order, lowest first. When a target quits, one view per (target, ender) may stay as the
    /// offline writer: the earliest-opened editable view, else the earliest-opened.
    seq: u64,
    viewer_name: String,
    target: Target,
    ender: bool,
    editable: bool,
    /// The mirror as the viewer sees it (view order, empty = air).
    shadow: Vec<Vec<u8>>,
    /// The target's storage as last agreed with this view (view order): the value at open, after
    /// each re-base, and after each flush. Compared against the storage found at the next edit or
    /// flush, it reveals writes this guest did not make (see the module doc).
    base: Vec<Vec<u8>>,
    /// Slots the viewer changed while the target was offline; written through when it is online.
    pending: BTreeSet<usize>,
    /// Changed mirror slots for the close audit.
    changed: BTreeSet<usize>,
}

/// Open views by viewer uuid. Never held across a host call: a host call can re-enter this guest's
/// handlers (a `gui.open` closes the viewer's previous view), and this mutex is not reentrant.
static VIEWS: Mutex<BTreeMap<String, View>> = Mutex::new(BTreeMap::new());

/// Monotonic open order for [`View::seq`].
static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Whether this guest registered `GuiClick`, `MenuClose`, and `InventoryDrag` exclusively for
/// mirror views (`register_handlers`) vs sharing them with other GUIs (`register_diff_handlers`).
static OWNS_GUI_EVENTS: AtomicBool = AtomicBool::new(false);

fn view_len(ender: bool) -> usize {
    if ender { ENDER_VIEW_LEN } else { INV_VIEW_LEN }
}

fn rows(ender: bool) -> i32 {
    if ender { 3 } else { 6 }
}

/// `get-contents` (wire) index of inventory mirror slot `view`.
pub fn wire_of_view(view: usize) -> usize {
    match view {
        0..=8 => 36 + view,
        9..=35 => view,
        36..=39 => 44 - view,
        _ => 45,
    }
}

/// Inventory mirror slot of a wire index, `None` for slots the mirror does not show.
pub fn view_of_wire(wire: usize) -> Option<usize> {
    match wire {
        36..=44 => Some(wire - 36),
        9..=35 => Some(wire),
        5..=8 => Some(44 - wire),
        45 => Some(40),
        _ => None,
    }
}

/// Hyphenated lowercase form of a UUID written hyphenated or simple, `None` for anything else.
fn normalize_uuid(text: &str) -> Option<String> {
    let hex: String = match text.len() {
        36 => {
            let dashes = [8, 13, 18, 23];
            if !text.bytes().enumerate().all(|(i, b)| if dashes.contains(&i) { b == b'-' } else { b.is_ascii_hexdigit() }) {
                return None;
            }
            text.chars().filter(|c| *c != '-').collect()
        }
        32 if text.bytes().all(|b| b.is_ascii_hexdigit()) => text.to_string(),
        _ => return None,
    };
    let h = hex.to_ascii_lowercase();
    Some(format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]))
}

/// Permission resolution: the first explicit verdict over the node list wins, else the actor's op level.
pub fn allowed(actor: &str, nodes: &[&str]) -> bool {
    nodes
        .iter()
        .find_map(|node| player::explicit_permission(actor, node))
        .unwrap_or_else(|| player::is_op(actor))
}

/// An explicit exemption on an online target. Offline targets have no permission snapshot: not exempt.
pub fn exempted(target_uuid: &str, ender: bool) -> bool {
    let nodes = if ender { EXEMPT_ENDER } else { EXEMPT_INV };
    nodes.iter().any(|node| player::explicit_permission(target_uuid, node) == Some(true))
}

/// Resolve an `/invsee`-style target: online player -> known offline player -> strict UUID,
/// returning `None` for unknown offline names instead of fabricating an offline-mode UUID.
fn resolve_target_with(
    arg: &str,
    online_lookup: impl FnOnce(&str) -> Option<(String, String)>,
    offline_lookup: impl FnOnce(&str) -> Option<(String, String)>,
) -> Option<Target> {
    if let Some((uuid, name)) = online_lookup(arg) {
        return Some(Target { uuid, name, online: true });
    }
    if let Some((uuid, name)) = offline_lookup(arg) {
        return Some(Target { uuid, name, online: false });
    }
    let uuid = normalize_uuid(arg)?;
    Some(Target { name: uuid.replace('-', ""), uuid, online: false })
}

/// `/invsee`-style target: an online player by name or UUID, else a known offline player from the
/// host (`player::offline_player`), else a strict UUID spelling. Unknown offline names return
/// `None` instead of fabricating an offline-mode UUID.
pub fn resolve_target(arg: &str) -> Option<Target> {
    resolve_target_with(
        arg,
        |a| server::get_player_info(a).map(|info| (info.uuid, info.name)),
        player::offline_player,
    )
}

fn pad(mut slots: Vec<Vec<u8>>, len: usize) -> Vec<Vec<u8>> {
    slots.resize(len, Vec::new());
    slots
}

/// The target's storage in view order.
fn read_storage(target: &Target, ender: bool) -> Vec<Vec<u8>> {
    match (target.online, ender) {
        (true, true) => pad(inventory::ender_chest(&target.uuid), ENDER_VIEW_LEN),
        (true, false) => {
            let all = inventory::get_contents(&target.uuid);
            (0..INV_VIEW_LEN).map(|v| all.get(wire_of_view(v)).cloned().unwrap_or_default()).collect()
        }
        (false, _) => pad(inventory::offline_storage(&target.uuid, ender), view_len(ender)),
    }
}

/// The equipment and padding slots of the inventory view: armour kinds, the offhand and locked padding.
fn restrictions(ender: bool) -> Vec<GuiSlot> {
    if ender {
        return Vec::new();
    }
    let armour = |slot: i32, name: &str| GuiSlot { slot, kind: GuiSlotKind::Armor(name.to_string()) };
    let mut slots = vec![
        armour(36, "boots"),
        armour(37, "leggings"),
        armour(38, "chestplate"),
        armour(39, "helmet"),
        GuiSlot { slot: 40, kind: GuiSlotKind::Offhand },
    ];
    slots.extend((INV_VIEW_LEN as i32..54).map(|slot| GuiSlot { slot, kind: GuiSlotKind::Locked }));
    slots
}

/// Open a mirror of `target` on `viewer`'s screen. The `(target,
/// ender)` storage has one writer whenever the target is offline, or while an existing view still
/// has offline edits to flush: otherwise two viewers could extract one playerdata stack. Presence
/// comes from the current player list, not the target's open-time snapshot. A target quit already
/// reduced its views to one per `(target, ender)` ([`on_player_quit`]), and its open order keeps the
/// earliest of them as that writer. Retire the previous
/// view before the host opens the new menu: the host closes the old menu and defers its
/// `MenuClose` until this guest window ends, after the new view is recorded. That close carries
/// the old instance, so it can never retire the new view; removing the old entry here still
/// flushes its pending grid first and keeps one view per viewer.
pub fn open(viewer: &str, viewer_name: &str, mut target: Target, ender: bool, editable: bool) -> Result<(), String> {
    target.online = server::get_player_info(&target.uuid).is_some();
    {
        let views = VIEWS.lock();
        if let Some((_, view)) = views.iter().find(|(other, view)| {
            other.as_str() != viewer
                && view.target.uuid == target.uuid
                && view.ender == ender
                && (!target.online || !view.pending.is_empty())
        }) {
            let what = if ender { "ender chest" } else { "inventory" };
            return Err(format!("{}'s {what} is already being viewed by {}!", target.name, view.viewer_name));
        }
    }
    retire(viewer);
    let shadow = read_storage(&target, ender);
    let items: Vec<GuiItem> = shadow
        .iter()
        .enumerate()
        .filter(|(_, stack)| !stack.is_empty())
        .map(|(slot, stack)| GuiItem { slot: slot as i32, stack: stack.clone() })
        .collect();
    let what = if ender { "enderchest" } else { "inventory" };
    let title = serde_json::json!({ "text": format!("{}'s {what}", target.name) }).to_string();
    gui::open_free_slots(viewer, &title, rows(ender), &items, &restrictions(ender));
    let Some(instance) = gui_context::current_instance(viewer) else { return Ok(()) };
    VIEWS.lock().insert(
        viewer.to_string(),
        View {
            instance,
            seq: NEXT_SEQ.fetch_add(1, AtomicOrdering::Relaxed),
            viewer_name: viewer_name.to_string(),
            target,
            ender,
            editable,
            base: shadow.clone(),
            shadow,
            pending: BTreeSet::new(),
            changed: BTreeSet::new(),
        },
    );
    listen(true);
    Ok(())
}

/// Open a spectator mirror view: opens an editable view when the nodes allow it and the target is
/// not exempt, or a read-only mirror otherwise. False, changing nothing, for an unknown target or
/// a spectator watching itself.
pub fn open_spectator(viewer: &str, viewer_name: &str, target_uuid: &str) -> bool {
    let Some(info) = server::get_player_info(target_uuid) else {
        return false;
    };
    if info.uuid == viewer {
        return false;
    }
    let target = Target { uuid: info.uuid, name: info.name, online: true };
    // `open_view`'s exemption gate: an exempt target is spectated only through the bypass, else the
    // read-only mirror (the fallback). The edit node is read when the view opened.
    let blocked = exempted(&target.uuid, false) && !allowed(viewer, BYPASS_INV);
    let editable = allowed(viewer, VIEW_INV) && !blocked && allowed(viewer, EDIT_INV);
    open(viewer, viewer_name, target, false, editable).is_ok()
}

/// Live target → viewer: the mirror slots of `changes` (wire slots of the inventory, or ender slots)
/// that are in view, each set on the viewer's grid when it differs from the mirror copy.
fn mirror_changes(target: &str, ender: bool, changes: &[InventorySlotChange], slot_of: impl Fn(usize) -> Option<usize>) {
    let updates: Vec<(String, u64, Vec<GuiItem>)> = {
        let mut views = VIEWS.lock();
        let mut updates = Vec::new();
        for (viewer, view) in views.iter_mut() {
            if view.ender != ender || view.target.uuid != target {
                continue;
            }
            let mut items = Vec::new();
            for change in changes {
                let Some(slot) = usize::try_from(change.slot).ok().and_then(&slot_of) else {
                    continue;
                };
                if slot < view.shadow.len() && view.shadow[slot] != change.after {
                    view.shadow[slot] = change.after.clone();
                    items.push(GuiItem { slot: slot as i32, stack: change.after.clone() });
                }
            }
            if !items.is_empty() {
                updates.push((viewer.clone(), view.instance, items));
            }
        }
        updates
    };
    for (viewer, instance, items) in updates {
        if gui_context::current_instance(&viewer) == Some(instance) {
            for item in items {
                gui::set_item(&viewer, &item);
            }
        }
    }
}

/// `inventory-changed` for `target`: the inventory slots of `changes` (wire order) reach its viewers.
pub fn inventory_changed(target: &str, changes: &[InventorySlotChange]) {
    mirror_changes(target, false, changes, view_of_wire);
}

/// `ender-chest-changed` for `target`.
pub fn ender_chest_changed(target: &str, changes: &[InventorySlotChange]) {
    mirror_changes(target, true, changes, |slot| (slot < ENDER_VIEW_LEN).then_some(slot));
}

/// The `gui-click` answer for a click in `viewer`'s own view: true cancels it. Padding is refused on
/// both kinds of view; a read-only view refuses everything that reaches the mirror (the top grid, and
/// any own-slot click that is not pickup, swap or throw: quick-move, drag, double-click, clone), as
/// the host's `click_allowed` did. An editable view also refuses a click on a mirror slot the online
/// target has changed since the viewer last saw it: the click would act on a stale copy, and the
/// target's change reaches the grid through its `inventory-changed`. Other viewers' clicks, and -999
/// (drop outside), are not ours.
pub fn cancels_click(viewer: &str, slot: i32, input: i32) -> bool {
    let Some((ender, editable)) = VIEWS.lock().get(viewer).map(|v| (v.ender, v.editable)) else {
        return false;
    };
    if slot == -999 {
        return false;
    }
    if slot < 0 {
        return true;
    }
    let len = view_len(ender) as i32;
    let grid = rows(ender) * 9;
    if slot >= len && slot < grid {
        return true;
    }
    if editable {
        // A click that reads or writes more than the clicked mirror slot — `PICKUP_ALL` scans the
        // whole menu (`AbstractContainerMenu`), shift-click merges into several slots,
        // quick-craft spreads the cursor — can act on the stale copy
        // of a slot the online target changed since the last per-tick `inventory-changed` batch, and
        // the write-through then keeps the target's value while the click engine already consumed the
        // copy (a double-click collect would duplicate, a shift-click into the mirror or a drag would
        // lose). Refuse the whole click before the engine runs, as the single-slot path does for the
        // clicked slot: a refused click resyncs the viewer's menu and cursor from the backing grid,
        // and the target's own values reach it through the next per-tick diff.
        let multi_slot = multi_slot_click(input, slot, grid);
        if multi_slot {
            return mirror_diverged(viewer);
        }
        return slot < len && target_moved(viewer, slot as usize);
    }
    slot < grid || !matches!(input, CLICK_PICKUP | CLICK_SWAP | CLICK_THROW)
}

/// Clicks that can read or write mirror slots other than the clicked one. Quick-craft is included
/// regardless of its start slot: a bottom-inventory start can still distribute onto the mirror.
fn multi_slot_click(input: i32, slot: i32, grid: i32) -> bool {
    input == CLICK_PICKUP_ALL || input == CLICK_QUICK_CRAFT || (input == CLICK_QUICK_MOVE && slot >= grid)
}

/// Whether the target of `viewer`'s mirror changed any mirror slot since the viewer last saw
/// it — the multi-slot form of [`target_moved`]. Online, `pending` slots are the viewer's own
/// offline edits (the target's value there is not staleness) and are ignored. Offline, an
/// outside replacement (a rollback) changed the storage without any event reaching this guest:
/// the divergence is detected here, the mirror is re-based on the spot ([`resync_offline`]) so
/// the refusal is one-shot, and the click is still refused. Pending slots are three-way
/// checked against `base` there: a pending slot the outside world moved since `base` refuses
/// the click (see [`apply_pending_precheck`]), one it converged on does not.
fn mirror_diverged(viewer: &str) -> bool {
    mirror_diverged_for(viewer, None)
}

/// [`mirror_diverged`] restricted to the mirror slots a click can touch: `None` when the click
/// can reach any slot (collect, bottom shift-click, quick-craft start), the touched set for a
/// drag, whose distribution writes exactly its listed slots.
fn mirror_diverged_for(viewer: &str, relevant: Option<&BTreeSet<usize>>) -> bool {
    let (ender, target, shadow, pending) = {
        let views = VIEWS.lock();
        let Some(view) = views.get(viewer) else {
            return false;
        };
        (
            view.ender,
            view.target.clone(),
            view.shadow.clone(),
            view.pending.iter().copied().collect::<Vec<usize>>(),
        )
    };
    if server::get_player_info(&target.uuid).is_none() {
        return resync_offline(viewer, relevant).refuses(relevant);
    }
    diverged_slots(&shadow, &pending, &target, ender, true).is_some()
}

/// The mirror slots whose current storage value differs from the shadow copy, skipping `pending`
/// slots (the viewer's own offline edits). `None` when nothing differs. Re-reading the storage is
/// a host call, so the shadow and pending list are passed in instead of locking `VIEWS` across it.
fn diverged_slots(
    shadow: &[Vec<u8>],
    pending: &[usize],
    target: &Target,
    ender: bool,
    online: bool,
) -> Option<Vec<usize>> {
    let live = read_storage(&Target { online, ..target.clone() }, ender);
    let slots: Vec<usize> = (0..shadow.len())
        .filter(|&slot| !pending.contains(&slot) && live.get(slot) != Some(&shadow[slot]))
        .collect();
    (!slots.is_empty()).then_some(slots)
}

/// Update `shadow` and `base` for non-pending slots whose stored value in `current` diverged from
/// `shadow`. Pending slots keep both their `shadow` and their original `base` so an external
/// rollback on a pending slot is still detected as a conflict on close or join flush.
fn apply_resync_offline(
    shadow: &mut [Vec<u8>],
    base: &mut [Vec<u8>],
    pending: &BTreeSet<usize>,
    current: &[Vec<u8>],
) -> Vec<usize> {
    let slots: Vec<usize> = (0..shadow.len())
        .filter(|&slot| !pending.contains(&slot) && current.get(slot) != Some(&shadow[slot]))
        .collect();
    for &slot in &slots {
        let value = current.get(slot).cloned().unwrap_or_default();
        shadow[slot] = value.clone();
        if let Some(agreed) = base.get_mut(slot) {
            *agreed = value;
        }
    }
    slots
}

/// Settle the `pending` slots a click is about to touch against the storage as it now stands,
/// before the click engine runs. For each relevant pending slot, three-way against `base`:
///
/// - `current == base`: nobody outside touched it; the viewer's edit stands, nothing changes.
/// - `current == shadow`: the outside write converged on the viewer's value. `base` takes that
///   agreed value (the pending edit stays), so the click the engine is about to run — a take, a
///   deposit, their inverse swap — is accepted by the applied-grid rebase instead of reading as
///   a conflict against the stale `base` and dropping the cursor stack it just moved.
/// - otherwise: a genuine conflict. The outside value stands: `shadow` and `base` take it and
///   the pending edit is dropped. The slot is returned so the caller refuses the click — the
///   engine never runs, the viewer's cursor keeps its stack, and the redrawn grid slot shows
///   the stored value.
///
/// Slots outside `relevant` (`None` = every pending slot) keep their `shadow` and original
/// `base`, so an unrelated click does not settle — or warn about — a conflict it cannot touch;
/// the conflict is still detected at the next click that touches the slot, edit batch, or flush.
/// Returns the conflicted slots settled here, in ascending order.
fn apply_pending_precheck(
    shadow: &mut [Vec<u8>],
    base: &mut [Vec<u8>],
    pending: &mut BTreeSet<usize>,
    current: &[Vec<u8>],
    relevant: Option<&BTreeSet<usize>>,
) -> Vec<usize> {
    let targets: Vec<usize> = pending
        .iter()
        .copied()
        .filter(|slot| relevant.map_or(true, |set| set.contains(slot)))
        .collect();
    let mut conflicts = Vec::new();
    for slot in targets {
        let Some(agreed) = base.get(slot).cloned() else {
            continue;
        };
        let now = current.get(slot).cloned().unwrap_or_default();
        if now == agreed {
            continue;
        }
        let Some(shown) = shadow.get(slot) else {
            continue;
        };
        if now == *shown {
            if let Some(slot_base) = base.get_mut(slot) {
                *slot_base = now;
            }
            continue;
        }
        if let Some(shown_slot) = shadow.get_mut(slot) {
            *shown_slot = now.clone();
        }
        if let Some(slot_base) = base.get_mut(slot) {
            *slot_base = now;
        }
        conflicts.push(slot);
    }
    for slot in &conflicts {
        pending.remove(slot);
    }
    conflicts
}

/// The outcome of one offline pre-click re-base ([`resync_offline`]).
struct OfflinePrecheck {
    /// Non-pending slots whose stored value diverged from the mirror, now re-based on it.
    diverged: Vec<usize>,
    /// Pending slots the outside world changed since `base` (and did not converge on), now
    /// settled on the stored value with the viewer's pending edit dropped.
    conflicts: Vec<usize>,
}

impl OfflinePrecheck {
    /// Whether a click touching `relevant` (`None` = any mirror slot) must be refused: it
    /// touches a settled diverged or conflicted slot, so it was aimed at the value the viewer
    /// last saw, not the stored one now on the grid. Converged and untouched slots never refuse.
    fn refuses(&self, relevant: Option<&BTreeSet<usize>>) -> bool {
        match relevant {
            None => !self.diverged.is_empty() || !self.conflicts.is_empty(),
            Some(set) => self.diverged.iter().chain(self.conflicts.iter()).any(|slot| set.contains(slot)),
        }
    }
}

/// Re-base `viewer`'s offline mirror on the target's playerdata as it stands, if an outside
/// write changed slots this view did not edit: those slots take the stored value (shadow,
/// grid, and `base` — the stored value is the new agreed state). The `pending` slots in
/// `relevant` (`None` = all of them) are settled by [`apply_pending_precheck`] in the same
/// bounded read; pending slots outside `relevant` keep the viewer's edits and their original
/// `base`. Settled slots are redrawn on the viewer's grid before the caller refuses the click
/// that found them, so the host's resync of the refused click shows the stored values with the
/// viewer's untouched cursor. No divergence, no writes and no redraws.
fn resync_offline(viewer: &str, relevant: Option<&BTreeSet<usize>>) -> OfflinePrecheck {
    let empty = OfflinePrecheck { diverged: Vec::new(), conflicts: Vec::new() };
    let (ender, target) = {
        let views = VIEWS.lock();
        let Some(view) = views.get(viewer) else {
            return empty;
        };
        (view.ender, view.target.clone())
    };
    let current = read_storage(&Target { online: false, ..target }, ender);
    let (instance, precheck, redraw) = {
        let mut views = VIEWS.lock();
        let Some(view) = views.get_mut(viewer) else {
            return empty;
        };
        let diverged = apply_resync_offline(&mut view.shadow, &mut view.base, &view.pending, &current);
        let conflicts =
            apply_pending_precheck(&mut view.shadow, &mut view.base, &mut view.pending, &current, relevant);
        let redraw = diverged
            .iter()
            .chain(&conflicts)
            .map(|&slot| GuiItem {
                slot: slot as i32,
                stack: view.shadow.get(slot).cloned().unwrap_or_default(),
            })
            .collect::<Vec<_>>();
        (view.instance, OfflinePrecheck { diverged, conflicts }, redraw)
    };
    if gui_context::current_instance(viewer) == Some(instance) {
        for item in &redraw {
            gui::set_item(viewer, item);
        }
    }
    if !precheck.conflicts.is_empty() {
        warn_conflicts(viewer, precheck.conflicts.len());
    }
    precheck
}

/// The `inventory-drag` answer for a drag in `viewer`'s own view: true cancels it. A drag commits in
/// one batch at its end packet (`AbstractContainerMenu.doClick`,
/// `AbstractContainerMenu`), so the per-addition refusals
/// of [`cancels_click`] cannot stop it — the veto the click engine offers before any quick-craft
/// write is this event. A drag that touches mirror slots of an editable view is refused when the
/// mirror is stale, for the same reason a multi-slot click is: the distribution would write the stale
/// copies of slots the target changed since the viewer last saw them, and the dropped write loses the
/// dragged items. The ender view's own rows are all mirror slots.
pub fn cancels_drag(viewer: &str, slots: &[i32]) -> bool {
    let (editable, len) = {
        let views = VIEWS.lock();
        let Some(view) = views.get(viewer) else {
            return false;
        };
        (view.editable, view_len(view.ender) as i32)
    };
    if !editable {
        // A read-only view refuses every drag that reaches the mirror, as `cancels_click` does for
        // its quick-craft packets: the end packet itself carries slot -999, which that hook cannot
        // refuse.
        return slots.iter().any(|&slot| slot >= 0 && slot < len);
    }
    let relevant: BTreeSet<usize> = slots
        .iter()
        .filter_map(|&slot| usize::try_from(slot).ok())
        .filter(|&slot| slot < len as usize)
        .collect();
    if relevant.is_empty() {
        return false;
    }
    // One bounded read settles the touched slots three-way, pending ones included: a drag over
    // a pending slot an outside restore replaced is refused before any cursor stack spreads
    // onto the stale copy, exactly as a multi-slot click is.
    mirror_diverged_for(viewer, Some(&relevant))
}

/// `inventory-drag` event: cancel what [`cancels_drag`] refuses.
pub fn on_inventory_drag(event: &mut InventoryDragEvent) -> bool {
    if !matches_live_event(&event.player) {
        return false;
    }
    let slots: Vec<i32> = event.new_items.iter().map(|(slot, _)| *slot).collect();
    if cancels_drag(&event.player, &slots) {
        event.cancelled = true;
    }
    true
}

/// `gui-click-applied` for `viewer`: its grid after an allowed click. An editable view writes the
/// changed slots through; a read-only view puts its mirror back.
pub fn grid_applied(viewer: &str, items: &[GuiItem]) {
    apply_grid(viewer, items);
}

/// Diff the viewer's grid against the mirror copy. Grid slots past the mirror are not ours to keep:
/// they are emptied.
fn apply_grid(viewer: &str, items: &[GuiItem]) {
    let (ender, editable, target, shadow, base, pending) = {
        let views = VIEWS.lock();
        let Some(view) = views.get(viewer) else {
            return;
        };
        (
            view.ender,
            view.editable,
            view.target.clone(),
            view.shadow.clone(),
            view.base.clone(),
            view.pending.iter().copied().collect::<Vec<usize>>(),
        )
    };
    let len = view_len(ender);
    let mut grid = vec![Vec::new(); len];
    let mut stray = Vec::new();
    for item in items {
        match usize::try_from(item.slot).ok().filter(|&slot| slot < len) {
            Some(slot) => grid[slot] = item.stack.clone(),
            None => stray.push(item.slot),
        }
    }
    for slot in stray {
        gui::set_item(viewer, &GuiItem { slot, stack: Vec::new() });
    }
    let changed: Vec<usize> = (0..len).filter(|&slot| grid[slot] != shadow[slot]).collect();
    if !editable {
        for slot in changed {
            gui::set_item(viewer, &GuiItem { slot: slot as i32, stack: shadow[slot].clone() });
        }
        return;
    }
    let online = server::get_player_info(&target.uuid).is_some();
    // A slot the target changed since the viewer last saw it keeps the target's value: the viewer's
    // stale change is dropped (`split_moved`), and its grid shows the live value.
    let mut own = changed;
    if online && !own.is_empty() {
        let live = read_storage(&Target { online: true, ..target.clone() }, ender);
        let (moved, rest) = split_moved(&own, &shadow, &live, &pending);
        resync_moved(viewer, &moved, &live);
        own = rest;
    } else if !online && (!own.is_empty() || !pending.is_empty()) {
        // Offline: nobody notifies this guest when another guest replaces the target's
        // playerdata (a rollback). One bounded read per edit batch detects it: the mirror
        // three-way-rebases on the storage as it stands before this batch applies, so a
        // stale take cannot keep offering a stack the replacement removed, and a slot
        // changed both sides keeps the outside value with the conflict reported.
        let current = read_storage(&Target { online: false, ..target.clone() }, ender);
        let pending_set: BTreeSet<usize> = pending.iter().copied().collect();
        let reb = rebase_offline_shadow(&shadow, &base, &current, &pending_set, &own, &grid);
        let conflicts = reb.conflicts.len();
        {
            let mut views = VIEWS.lock();
            if let Some(view) = views.get_mut(viewer) {
                view.shadow = reb.shadow.clone();
                view.base = current.clone();
                for slot in &reb.conflicts {
                    view.pending.remove(slot);
                }
            }
        }
        for slot in &reb.resync {
            gui::set_item(viewer, &GuiItem { slot: *slot as i32, stack: reb.shadow[*slot].clone() });
        }
        if conflicts > 0 {
            warn_conflicts(viewer, conflicts);
        }
        own = reb.accepted;
    }
    if own.is_empty() {
        return;
    }
    if online {
        let mut write: Vec<usize> = own.iter().chain(pending.iter()).copied().collect();
        write.sort_unstable();
        write.dedup();
        write_live(&target.uuid, ender, &write, &grid);
    }
    let mut views = VIEWS.lock();
    if let Some(view) = views.get_mut(viewer) {
        for &slot in &own {
            view.shadow[slot] = grid[slot].clone();
            view.changed.insert(slot);
        }
        if online {
            // `write_live` above received every pending slot as well as this edit's slots. They
            // are no longer offline edits, so another online viewer may now open.
            view.pending.clear();
        } else {
            view.pending.extend(own);
        }
    }
}

/// Split the viewer's changed mirror slots into `(moved, own)`. A slot is moved when the target's live
/// value differs from the mirror copy: the target changed it since the viewer last saw it, so the
/// viewer's value for it is stale. A `pending` slot (an offline edit not yet written) is the viewer's own
/// change, whatever the target holds. The rest are the viewer's own changes.
fn split_moved(changed: &[usize], shadow: &[Vec<u8>], live: &[Vec<u8>], pending: &[usize]) -> (Vec<usize>, Vec<usize>) {
    changed.iter().copied().partition(|&slot| !pending.contains(&slot) && live.get(slot) != Some(&shadow[slot]))
}

/// Partition pending offline writes by whether the storage moved under them. A pending slot may be
/// written when the current storage still equals `base` (nobody outside this guest touched it) or
/// already equals the viewer's `shadow` (the outside write converged on the viewer's value, so
/// writing it changes nothing). Any other current value is an outside change this view never saw —
/// the slot is dropped, never overwritten. Returns `(write, dropped)`.
fn flushable_slots(
    base: &[Vec<u8>],
    current: &[Vec<u8>],
    shadow: &[Vec<u8>],
    pending: &BTreeSet<usize>,
) -> (Vec<usize>, Vec<usize>) {
    pending.iter().copied().partition(|&slot| {
        let now = current.get(slot);
        now == base.get(slot) || now == shadow.get(slot)
    })
}

/// The outcome of [`rebase_offline_shadow`].
struct OfflineRebase {
    /// The mirror copy with outside changes taken over (conflicted and untouched slots).
    shadow: Vec<Vec<u8>>,
    /// This batch's edited slots that may still be applied on the rebased mirror.
    accepted: Vec<usize>,
    /// Slots changed both here and outside: the outside value stands.
    conflicts: Vec<usize>,
    /// Slots whose shown grid value is now wrong and must be redrawn from `shadow`.
    resync: Vec<usize>,
}

/// Three-way rebase of an offline mirror on the storage as it now stands, run before a batch of
/// the viewer's edits is applied. `base` is the last agreed storage, `shadow` the viewer's copy
/// (pending slots already diverge from `base` by the viewer's offline edits), `current` a fresh
/// read, `own` this batch's changed slots and `grid` the grid after the click. A slot the outside
/// changed (`current != base`) takes the outside value when the viewer did not change it, and is
/// a conflict — outside value stands, viewer's edit dropped — when the viewer did and the two
/// values differ. A pending slot the outside converged on (`current == shadow`, the viewer's
/// pre-click value) is no conflict either: the engine acted on exactly the stored stack, so this
/// batch's edit inverts that stack cleanly and is accepted — the applied-grid safety net for a
/// click whose precheck ([`apply_pending_precheck`]) did not re-base `base` first. Slots the
/// outside did not touch behave exactly as before.
fn rebase_offline_shadow(
    shadow: &[Vec<u8>],
    base: &[Vec<u8>],
    current: &[Vec<u8>],
    pending: &BTreeSet<usize>,
    own: &[usize],
    grid: &[Vec<u8>],
) -> OfflineRebase {
    let empty: &[u8] = &[];
    let mut rebased = shadow.to_vec();
    let mut accepted = Vec::new();
    let mut conflicts = Vec::new();
    let mut resync = Vec::new();
    for slot in 0..shadow.len() {
        let now = current.get(slot).map_or(empty, Vec::as_slice);
        let agreed = base.get(slot).map_or(empty, Vec::as_slice);
        if now == agreed {
            if own.contains(&slot) {
                accepted.push(slot);
            }
            continue;
        }
        if now == shadow[slot].as_slice() {
            // Converged pending slot: the stored stack is the one the viewer saw (and the one
            // the engine just inverted), so this batch's edit stands on it.
            if own.contains(&slot) {
                accepted.push(slot);
            }
            continue;
        }
        let viewer_value: &[u8] = if own.contains(&slot) {
            grid.get(slot).map_or(empty, Vec::as_slice)
        } else {
            shadow[slot].as_slice()
        };
        if now == viewer_value {
            // Both sides arrived at the same stack: no conflict, nothing to redraw.
            if own.contains(&slot) {
                accepted.push(slot);
            }
            continue;
        }
        rebased[slot] = now.to_vec();
        if pending.contains(&slot) || own.contains(&slot) {
            conflicts.push(slot);
        }
        if grid.get(slot).map_or(empty, Vec::as_slice) != now {
            resync.push(slot);
        }
    }
    OfflineRebase { shadow: rebased, accepted, conflicts, resync }
}

/// Log-viewer-side counterpart of [`warn_conflicts`] for flushes at close, where no viewer
/// remains to warn: dropped slots are named so the loss is auditable, never silent.
fn log_conflicts(target_name: &str, dropped: &[usize]) {
    if !dropped.is_empty() {
        log::log(
            log::Level::Warn,
            &format!(
                "invsee: dropped {} conflicting edit(s) for {} on slots {:?} (kept current value)",
                dropped.len(),
                target_name,
                dropped
            ),
        );
    }
}

/// Clean-room prefix for `beichen-inventorywatch` messages.
const CHAT_PREFIX_OPEN: &str = "[";
const CHAT_PREFIX_LABEL: &str = "InvWatch";
const CHAT_PREFIX_CLOSE: &str = "] ";

/// Render a tiny MiniMessage-like string (`<aqua>`, `<green>`, `<red>`, `<yellow>`, `<gray>`,
/// `<dark_gray>`, `<white>`, and matching closing tags) into an MC 26.4 JSON text component while
/// preserving unknown `<...>` placeholders (such as `<player>`, `<item>`, `<source>`, `<target>`)
/// verbatim. Uses a color stack so closing tags restore the outer color.
pub fn format_json(input: &str) -> String {
    let mut parts: Vec<serde_json::Value> = Vec::with_capacity(8);
    parts.push(serde_json::json!({ "text": CHAT_PREFIX_OPEN, "color": "dark_gray" }));
    parts.push(serde_json::json!({ "text": CHAT_PREFIX_LABEL, "color": "aqua" }));
    parts.push(serde_json::json!({ "text": CHAT_PREFIX_CLOSE, "color": "dark_gray" }));

    let mut stack: Vec<&'static str> = Vec::new();
    let mut buf = String::with_capacity(input.len());
    let mut rest = input;

    let flush = |buf: &mut String, stack: &[&'static str], parts: &mut Vec<serde_json::Value>| {
        if buf.is_empty() {
            return;
        }
        let text = std::mem::take(buf);
        if let Some(&color) = stack.last() {
            parts.push(serde_json::json!({ "text": text, "color": color }));
        } else {
            parts.push(serde_json::json!({ "text": text }));
        }
    };

    while let Some(lt) = rest.find('<') {
        buf.push_str(&rest[..lt]);
        let after_lt = &rest[lt + 1..];
        let Some(gt) = after_lt.find('>') else {
            buf.push('<');
            buf.push_str(after_lt);
            rest = "";
            break;
        };
        let tag = &after_lt[..gt];
        let next = &after_lt[gt + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            if let Some(color) = mm_color(name)
                && let Some(pos) = stack.iter().rposition(|&c| c == color)
            {
                flush(&mut buf, &stack, &mut parts);
                stack.truncate(pos);
                rest = next;
                continue;
            }
            if name == "reset" {
                flush(&mut buf, &stack, &mut parts);
                stack.clear();
                rest = next;
                continue;
            }
        } else if let Some(color) = mm_color(tag) {
            flush(&mut buf, &stack, &mut parts);
            stack.push(color);
            rest = next;
            continue;
        }
        // Unknown `<...>` tag (e.g. `<player>`, `<item>`): keep literally!
        buf.push('<');
        buf.push_str(tag);
        buf.push('>');
        rest = next;
    }
    buf.push_str(rest);
    flush(&mut buf, &stack, &mut parts);

    serde_json::json!({ "text": "", "extra": parts }).to_string()
}

fn mm_color(tag: &str) -> Option<&'static str> {
    match tag {
        "aqua" => Some("aqua"),
        "dark_aqua" => Some("dark_aqua"),
        "green" => Some("green"),
        "red" => Some("red"),
        "yellow" => Some("yellow"),
        "gray" => Some("gray"),
        "dark_gray" => Some("dark_gray"),
        "white" => Some("white"),
        "gold" => Some("gold"),
        _ => None,
    }
}

/// Tell a viewer that `count` of its offline edits lost to a newer outside value (a rollback or
/// another guest's write replaced the storage under the open mirror).
fn warn_conflicts(viewer: &str, count: usize) {
    let message = format!(
        "<yellow>{count}</yellow> <gray>edit(s) conflicted with the player's current data: kept the current value and discarded your edit.</gray>"
    );
    server::send_chat(
        &ChatTarget::Player(viewer.to_string()),
        &format_json(&message),
    );
}

/// Show the target's live value on the viewer's grid for the mirror slots it changed since the viewer
/// last saw them, and take that value as the viewer's mirror copy.
fn resync_moved(viewer: &str, moved: &[usize], live: &[Vec<u8>]) {
    if moved.is_empty() {
        return;
    }
    let (instance, updates): (u64, Vec<GuiItem>) = {
        let mut views = VIEWS.lock();
        let Some(view) = views.get_mut(viewer) else {
            return;
        };
        let items = moved
            .iter()
            .map(|&slot| {
                view.shadow[slot] = live[slot].clone();
                GuiItem { slot: slot as i32, stack: live[slot].clone() }
            })
            .collect();
        (view.instance, items)
    };
    if gui_context::current_instance(viewer) == Some(instance) {
        for item in &updates {
            gui::set_item(viewer, item);
        }
    }
}

/// Whether the target changed mirror slot `slot` since `viewer` last saw it. Online, a pending
/// slot is the viewer's own offline edit: false. Offline, an outside replacement is detected
/// the same way ([`resync_offline`] re-bases the mirror first, so the refusal is one-shot) —
/// pending slots included: skipping them here let the click engine run on a slot a restore had
/// replaced since `base` (a take offered the restored stack's stale copy, a deposit or swap
/// moved the cursor stack into the slot), and the applied-grid rebase then dropped the slot's
/// edit with the cursor stack already consumed. The slot is therefore three-way settled before
/// the engine runs ([`apply_pending_precheck`]): refused when the outside value conflicts, and
/// allowed — on the re-based `base` — when it converged on the viewer's value.
fn target_moved(viewer: &str, slot: usize) -> bool {
    let (ender, target, seen, pending_slot) = {
        let views = VIEWS.lock();
        let Some(view) = views.get(viewer) else {
            return false;
        };
        (
            view.ender,
            view.target.clone(),
            view.shadow.get(slot).cloned().unwrap_or_default(),
            view.pending.contains(&slot),
        )
    };
    if server::get_player_info(&target.uuid).is_some() {
        if pending_slot {
            return false;
        }
        let live = read_storage(&Target { online: true, ..target }, ender);
        return live.get(slot) != Some(&seen);
    }
    let relevant: BTreeSet<usize> = [slot].into_iter().collect();
    resync_offline(viewer, Some(&relevant)).refuses(Some(&relevant))
}

/// `PlayerJoin` of `uuid`: the mirrors of that target, opened while it was offline, write their
/// pending offline edits into the live inventory and switch to its live storage (see
/// [`switch_to_live`]).
pub fn target_joined(uuid: &str) {
    let viewers: Vec<String> = VIEWS
        .lock()
        .iter()
        .filter(|(_, view)| view.target.uuid == uuid && (!view.target.online || !view.pending.is_empty()))
        .map(|(viewer, _)| viewer.clone())
        .collect();
    for viewer in viewers {
        switch_to_live(&viewer);
    }
}

/// Re-base an offline mirror on its target's live storage and apply the viewer's offline edits to
/// it. `PlayerList.placeNewPlayer` loads the saved inventory into the player and initializes its
/// menu before the join hook runs (`PlayerList`), and the
/// joining client cannot act until the join tick ends, so writing the pending slots here is the
/// earliest point where the target's live inventory loses the stack the viewer already took from
/// the offline copy: deferring it to the viewer's next change or close leaves a second copy in the
/// target's hands. The pending slots are then cleared, which releases the `(target, ender)`
/// reservation; the view stays open and keeps its editability.
fn switch_to_live(viewer: &str) {
    let (ender, target, shadow, base, pending) = {
        let views = VIEWS.lock();
        let Some(view) = views.get(viewer) else {
            return;
        };
        (
            view.ender,
            view.target.clone(),
            view.shadow.clone(),
            view.base.clone(),
            view.pending.clone(),
        )
    };
    // Read the just-loaded live storage first and partition the pending slots against `base`:
    // another guest may have replaced the playerdata while the mirror was open (a rollback), and
    // those slots must not be overwritten with the viewer's stale edits — the outside value
    // stands and the conflict is reported. Clean slots write through exactly as before, so the
    // copy below starts from the target's inventory with those edits already applied; building
    // the post-write storage locally keeps this at one read.
    let target = Target { online: true, ..target };
    let live = read_storage(&target, ender);
    let (write, dropped) = flushable_slots(&base, &live, &shadow, &pending);
    if !write.is_empty() {
        write_live(&target.uuid, ender, &write, &shadow);
    }
    let mut post = live;
    for &slot in &write {
        post[slot] = shadow[slot].clone();
    }
    let (copy, shown) = refresh_copy(&shadow, &post, &BTreeSet::new());
    let instance = {
        let mut views = VIEWS.lock();
        let Some(view) = views.get_mut(viewer) else {
            return;
        };
        view.target.online = true;
        view.shadow = copy.clone();
        view.base = post;
        view.pending.clear();
        view.instance
    };
    if gui_context::current_instance(viewer) == Some(instance) {
        for slot in shown {
            gui::set_item(viewer, &GuiItem { slot: slot as i32, stack: copy[slot].clone() });
        }
    }
    if !dropped.is_empty() {
        warn_conflicts(viewer, dropped.len());
    }
}

/// Re-base a view on its target's storage when the target quits. The quit path saves the player
/// before it dispatches the event and only removes it from the player list afterwards
/// (`crates/server/src/server.rs:3189-3200`, `PlayerList`), so this live read is exactly
/// what the save just wrote — reading `offline_storage` here would see the player still listed and
/// answer an empty storage. Refreshing matters: a stale shadow could offer a stack the target no
/// longer has, which the viewer would keep after flushing an already-empty slot.
fn switch_to_offline(viewer: &str) {
    let (ender, target, shadow, pending) = {
        let views = VIEWS.lock();
        let Some(view) = views.get(viewer) else {
            return;
        };
        (view.ender, view.target.clone(), view.shadow.clone(), view.pending.clone())
    };
    let saved = read_storage(&Target { online: true, ..target }, ender);
    let (copy, shown) = refresh_copy(&shadow, &saved, &pending);
    let instance = {
        let mut views = VIEWS.lock();
        let Some(view) = views.get_mut(viewer) else {
            return;
        };
        view.target.online = false;
        view.shadow = copy.clone();
        // The quit save is the new agreed storage; pending slots diverge from it by the
        // viewer's edits alone, which is exactly what the next conflict check compares.
        view.base = saved;
        view.instance
    };
    if gui_context::current_instance(viewer) == Some(instance) {
        for slot in shown {
            gui::set_item(viewer, &GuiItem { slot: slot as i32, stack: copy[slot].clone() });
        }
    }
}

/// The mirror copy of an offline target once it is online: the live storage, except the slots the viewer
/// edited offline (`pending`), which keep the viewer's value until they are written through. Also returns
/// the slots whose shown value changes, since the viewer sees the copy it had.
fn refresh_copy(shadow: &[Vec<u8>], live: &[Vec<u8>], pending: &BTreeSet<usize>) -> (Vec<Vec<u8>>, Vec<usize>) {
    let copy: Vec<Vec<u8>> = (0..shadow.len())
        .map(|slot| {
            if pending.contains(&slot) {
                shadow[slot].clone()
            } else {
                live.get(slot).cloned().unwrap_or_default()
            }
        })
        .collect();
    let shown = (0..copy.len()).filter(|&slot| copy[slot] != shadow[slot]).collect();
    (copy, shown)
}

/// Write mirror slots `slots` of `grid` into the online target's storage.
fn write_live(target: &str, ender: bool, slots: &[usize], grid: &[Vec<u8>]) {
    if ender {
        let mut all = pad(inventory::ender_chest(target), ENDER_VIEW_LEN);
        for &slot in slots {
            all[slot] = grid[slot].clone();
        }
        inventory::set_ender_chest(target, &all);
    } else {
        for &slot in slots {
            let stack = &grid[slot];
            inventory::set_item(target, wire_of_view(slot) as u32, (!stack.is_empty()).then_some(stack.as_slice()));
        }
    }
}

/// Offline close: the slots the viewer changed while the target was offline, written over a fresh read of its
/// playerdata. Writing the whole open-time mirror back would revert what another writer put in the file while the
/// view was open (`/invgive`, `/invclear`) and the target's last changes before it left. Pending
/// slots an outside writer changed since `base` are dropped instead of written (see
/// [`flushable_slots`]); the returned conflicts are for the caller's log line. False when the write fails.
fn write_offline(view: &View) -> (bool, Vec<usize>) {
    write_offline_slots(&view.target.uuid, view.ender, &view.shadow, &view.base, &view.pending)
}

/// [`write_offline`] for the pending slots `pending` of the mirror `shadow` against the agreed
/// `base`. Returns `(saved, dropped)`: dropped slots keep the value the fresh read found, and
/// when nothing is safely writable the file is not touched at all (no save, no churn).
fn write_offline_slots(
    target_uuid: &str,
    ender: bool,
    shadow: &[Vec<u8>],
    base: &[Vec<u8>],
    pending: &BTreeSet<usize>,
) -> (bool, Vec<usize>) {
    if pending.is_empty() {
        return (true, Vec::new());
    }
    let mut slots = pad(inventory::offline_storage(target_uuid, ender), view_len(ender));
    let (write, dropped) = flushable_slots(base, &slots, shadow, pending);
    if write.is_empty() {
        return (true, dropped);
    }
    for &slot in &write {
        slots[slot] = shadow[slot].clone();
    }
    (inventory::set_offline_storage(target_uuid, ender, &slots), dropped)
}

/// Remove a view before a replacement host call can dispatch its deferred close. Its accepted edits
/// are already in `shadow`; flush those to the old target, never the replacement's grid.
fn retire(viewer: &str) {
    let previous = VIEWS.lock().remove(viewer);
    if let Some(view) = previous {
        finish_view(view);
    }
}

/// Commit accepted edits before stop removes the viewers and drops their cursors. Guests receive
/// no menu-close event after disable. The host still owns the windows and their cursors.
pub fn flush_on_disable() {
    let views = std::mem::take(&mut *VIEWS.lock());
    for view in views.into_values() {
        flush_pending(&view);
    }
}

fn flush_pending(view: &View) {
    if !view.editable || view.pending.is_empty() {
        return;
    }
    if server::get_player_info(&view.target.uuid).is_some() {
        let slots: Vec<usize> = view.pending.iter().copied().collect();
        write_live(&view.target.uuid, view.ender, &slots, &view.shadow);
    } else {
        let (saved, dropped) = write_offline(view);
        if !saved {
            log::log(log::Level::Warn, &format!("invsee: playerdata write failed for {}", view.target.name));
        }
        log_conflicts(&view.target.name, &dropped);
    }
}

/// Flush one open view's pending edits to its target's storage now, keeping the view open. Runs before an
/// external offline write ([`edit_offline`]) so that write starts from the viewer's edits.
fn flush_view(viewer: &str) -> bool {
    let (target, ender, shadow, base, pending, editable) = {
        let views = VIEWS.lock();
        let Some(view) = views.get(viewer) else {
            return true;
        };
        (
            view.target.clone(),
            view.ender,
            view.shadow.clone(),
            view.base.clone(),
            view.pending.clone(),
            view.editable,
        )
    };
    if !editable || pending.is_empty() {
        return true;
    }
    if server::get_player_info(&target.uuid).is_some() {
        let slots: Vec<usize> = pending.iter().copied().collect();
        write_live(&target.uuid, ender, &slots, &shadow);
    } else {
        let (saved, dropped) = write_offline_slots(&target.uuid, ender, &shadow, &base, &pending);
        if !saved {
            log::log(log::Level::Warn, &format!("invsee: playerdata write failed for {}", target.name));
            // The edits stay pending: the external write cannot see them, and dropping them here would
            // lose the viewer's stacks.
            return false;
        }
        log_conflicts(&target.name, &dropped);
        // Dropped slots keep their (stale) shadow value until [`rebase_offline`] runs right
        // after the external write this flush precedes, which re-bases the mirror on the
        // storage actually standing — dropped viewer values included nowhere.
    }
    if let Some(view) = VIEWS.lock().get_mut(viewer) {
        view.pending.clear();
    }
    true
}

/// Re-base an open mirror on its target's playerdata after an external offline write ([`edit_offline`]).
/// The viewer sees the stacks the write added and the ones it removed, and the mirror copy no longer
/// offers a stack the storage no longer holds (a take of it would duplicate the stack the write moved).
fn rebase_offline(viewer: &str) {
    let (target, ender, shadow) = {
        let views = VIEWS.lock();
        let Some(view) = views.get(viewer) else {
            return;
        };
        (view.target.clone(), view.ender, view.shadow.clone())
    };
    // A target that joined meanwhile is the live writer; [`switch_to_live`] owns that re-base.
    if server::get_player_info(&target.uuid).is_some() {
        return;
    }
    let live = pad(inventory::offline_storage(&target.uuid, ender), view_len(ender));
    let (copy, shown) = refresh_copy(&shadow, &live, &BTreeSet::new());
    let instance = {
        let mut views = VIEWS.lock();
        let Some(view) = views.get_mut(viewer) else {
            return;
        };
        view.shadow = copy.clone();
        view.base = live;
        view.instance
    };
    if gui_context::current_instance(viewer) == Some(instance) {
        for slot in shown {
            gui::set_item(viewer, &GuiItem { slot: slot as i32, stack: copy[slot].clone() });
        }
    }
}

/// The all-flushes-succeeded gate for [`edit_offline`], separated from the WIT calls so the failure
/// ordering is testable: a failed flush leaves its view's `shadow`/`pending` untouched, and neither
/// the external mutation nor any re-base may run (a re-base could replace the only in-memory copy of
/// a pending stack with an empty storage read).
fn edit_offline_checked<R>(
    viewers: &[String],
    mut flush: impl FnMut(&str) -> bool,
    edit: impl FnOnce() -> R,
    mut rebase: impl FnMut(&str),
) -> Result<R, ()> {
    for viewer in viewers {
        if !flush(viewer) {
            return Err(());
        }
    }
    let out = edit();
    for viewer in viewers {
        rebase(viewer);
    }
    Ok(out)
}

/// Run an external offline write of the `(target, ender)` playerdata through the single-writer rule the
/// mirrors keep: every open view of that storage flushes its pending offline edits before `edit` runs, and
/// is re-based on the storage it wrote afterwards. Without this the external write reads a playerdata the
/// viewer already changed — so a gift lands in a slot the viewer edited, and the next close or join writes
/// the pending slot over it, destroying the stack — and the open mirror keeps showing stacks a clear
/// removed, which the viewer can still take.
///
/// `Err(())` means a mirror could not save its pending edits. The caller must not run `edit`:
/// offline give/clear must load, mutate, and save as one operation and never mutate after a failed
/// load. The failed view keeps its pending stack for a later retry, and no view is re-based over it.
/// Clone `source`'s full inventory (41 slots: 36 container + 4 armor + offhand) or
/// ender chest (27 slots) into `dest`, handling all four online/offline combinations
/// cleanly while flushing and rebasing any open InvSee mirrors.
pub fn clone_storage(source: &Target, dest: &Target, ender: bool) -> Result<(), String> {
    let slots = if source.online {
        read_storage(source, ender)
    } else {
        edit_offline(&source.uuid, ender, || read_storage(source, ender))
            .map_err(|()| format!("Could not flush open InvSee edits for {}.", source.name))?
    };

    if dest.online {
        if ender {
            inventory::set_ender_chest(&dest.uuid, &slots);
        } else {
            let mut all = inventory::get_contents(&dest.uuid);
            if all.len() < 46 {
                all.resize(46, Vec::new());
            }
            for (v, stack) in slots.into_iter().enumerate().take(INV_VIEW_LEN) {
                all[wire_of_view(v)] = stack;
            }
            inventory::set_contents(&dest.uuid, &all);
        }
        Ok(())
    } else {
        let saved = edit_offline(&dest.uuid, ender, || {
            inventory::set_offline_storage(&dest.uuid, ender, &slots)
        })
        .map_err(|()| format!("Could not save open InvSee edits for {}.", dest.name))?;
        if saved {
            Ok(())
        } else {
            Err(format!("Could not write offline storage for {}.", dest.name))
        }
    }
}

pub fn edit_offline<R>(target_uuid: &str, ender: bool, edit: impl FnOnce() -> R) -> Result<R, ()> {
    let viewers: Vec<String> = VIEWS
        .lock()
        .iter()
        .filter(|(_, view)| view.target.uuid == target_uuid && view.ender == ender)
        .map(|(viewer, _)| viewer.clone())
        .collect();
    edit_offline_checked(&viewers, flush_view, edit, rebase_offline)
}

/// Flush a removed view's pending edits and append its close audit.
fn finish_view(view: View) {
    flush_pending(&view);
    let changed = if view.changed.is_empty() {
        "-".to_string()
    } else {
        view.changed.iter().map(|slot| slot.to_string()).collect::<Vec<_>>().join(",")
    };
    let line = format!("{} {} {} {}\n", iso_utc(clock::now_millis()), view.viewer_name, view.target.name, changed);
    if let Err(e) = storage::append_file(LOG_FILE, line.as_bytes()) {
        log::log(log::Level::Warn, &format!("invsee: cannot append {LOG_FILE}: {e}"));
    }
    let no_views = VIEWS.lock().is_empty();
    if no_views {
        listen(false);
    }
}

/// Clicks write through on `gui-click-applied`. Closing only flushes this
/// instance's pending edits and audit; an empty close list is never a save.
fn menu_closed(viewer: &str, instance: u64) {
    let view = {
        let mut views = VIEWS.lock();
        if views.get(viewer).is_some_and(|v| v.instance == instance) {
            views.remove(viewer)
        } else {
            None
        }
    };
    if let Some(view) = view {
        finish_view(view);
    }
}

fn matches_live_event(viewer: &str) -> bool {
    let Some(instance) = gui_context::event_instance() else { return false };
    if !VIEWS.lock().get(viewer).is_some_and(|v| v.instance == instance) {
        return false;
    }
    gui_context::current_instance(viewer) == Some(instance)
}

/// `PlayerQuitEvent` — the player's own mirror goes with them, and mirrors of that player become
/// offline views. A stale viewer would answer a rejoined player's clicks in another plugin's free
/// GUI as if they were mirror slots; a target snapshot left online would skip the join rebase and
/// could release its offline reservation to a second viewer.
///
/// At most one view per `(target, ender)` in this guest's map may hold editable offline state.
/// While the target was online every view was live-backed, so the extra mirrors are force-closed
/// with a message (each of their clicks already wrote through; they have nothing pending to flush)
/// and the kept view is re-based on the storage the quitting save wrote. Without this, both viewers
/// would take the same pre-quit stack from their own shadow and both flush an emptied slot over one
/// playerdata file.
pub fn on_player_quit(player: &str) {
    let view = VIEWS.lock().remove(player);
    if let Some(view) = view {
        finish_view(view);
    }
    for (viewer, view, writer) in close_extra_views(player) {
        // The writer's `viewer_name` snapshot can be a uuid (the command sender's name field is not
        // always a display name); the player list is authoritative while the writer is online.
        let writer_name = server::get_player_info(&writer).map(|info| info.name).unwrap_or(writer);
        let what = if view.ender { "ender chest" } else { "inventory" };
        let message = format!(
            "<yellow>Your view was closed:</yellow> <aqua>{}</aqua><gray>'s {what} can now only be viewed by</gray> <white>{writer_name}</white> <gray>because the player disconnected!</gray>",
            view.target.name
        );
        server::send_chat(&ChatTarget::Player(viewer.clone()), &format_json(&message));
        gui::close(&viewer);
        finish_view(view);
    }
    let kept: Vec<String> = VIEWS
        .lock()
        .iter()
        .filter(|(_, view)| view.target.uuid == player)
        .map(|(viewer, _)| viewer.clone())
        .collect();
    for viewer in kept {
        switch_to_offline(&viewer);
    }
}

/// The target `player` quit: pick the one view per `(target, ender)` that may hold the offline
/// storage — the earliest-opened editable view, else the earliest-opened — and remove every other
/// view of the target so it can be closed. Returns `(viewer, view, writer uuid)` for each removed
/// view; the writer is named in the close message.
fn close_extra_views(player: &str) -> Vec<(String, View, String)> {
    let mut views = VIEWS.lock();
    let mut writers: BTreeMap<bool, (bool, u64, String)> = BTreeMap::new();
    for (viewer, view) in views.iter() {
        if view.target.uuid != player {
            continue;
        }
        let better = match writers.get(&view.ender) {
            Some((editable, seq, _)) => {
                (view.editable && !*editable) || (view.editable == *editable && view.seq < *seq)
            }
            None => true,
        };
        if better {
            writers.insert(view.ender, (view.editable, view.seq, viewer.clone()));
        }
    }
    let keep: BTreeSet<&str> = writers.values().map(|(_, _, viewer)| viewer.as_str()).collect();
    let removed: Vec<String> = views
        .iter()
        .filter(|(viewer, view)| view.target.uuid == player && !keep.contains(viewer.as_str()))
        .map(|(viewer, _)| viewer.clone())
        .collect();
    removed
        .into_iter()
        .filter_map(|viewer| {
            let view = views.remove(&viewer)?;
            let writer = writers.get(&view.ender).map(|(_, _, writer)| writer.clone()).unwrap_or_default();
            Some((viewer, view, writer))
        })
        .collect()
}

/// Register every handler a mirror needs; call from `on-enable` of the guest that owns the mirror
/// commands. All mirror GUI and per-tick diff handlers start muted and run only while a view is open.
pub fn register_handlers() {
    events::register(EventKind::GuiClick, Priority::Normal, false);
    events::register(EventKind::MenuClose, Priority::Normal, false);
    events::register(EventKind::PlayerQuit, Priority::Normal, false);
    events::register(EventKind::InventoryDrag, Priority::Normal, false);
    OWNS_GUI_EVENTS.store(true, AtomicOrdering::Relaxed);
    register_diff_handlers();
}

/// Register the three per-tick diff handlers only, for a guest that already routes `gui-click`,
/// `menu-close` and `inventory-drag` (the UHC guest) and opens mirrors itself. Call from `on-enable`.
pub fn register_diff_handlers() {
    events::register(EventKind::GuiClickApplied, Priority::Normal, false);
    events::register(EventKind::InventoryChanged, Priority::Normal, false);
    events::register(EventKind::EnderChestChanged, Priority::Normal, false);
    listen(false);
}

/// Mute or unmute mirror handlers: they run only while a view is open (`events.set-listening`).
fn listen(on: bool) {
    events::set_listening(EventKind::InventoryChanged, on);
    events::set_listening(EventKind::EnderChestChanged, on);
    events::set_listening(EventKind::GuiClickApplied, on);
    if OWNS_GUI_EVENTS.load(AtomicOrdering::Relaxed) {
        events::set_listening(EventKind::GuiClick, on);
        events::set_listening(EventKind::MenuClose, on);
        events::set_listening(EventKind::InventoryDrag, on);
    }
}

/// `gui-click` event: cancel what [`cancels_click`] refuses.
pub fn on_gui_click(event: &mut GuiClickEvent) -> bool {
    if !matches!(event.kind, GuiKind::Free) || !matches_live_event(&event.player) {
        return false;
    }
    if cancels_click(&event.player, event.slot, event.input) {
        event.result = GuiClickResult::Cancel;
    }
    true
}

/// `gui-click-applied` event.
pub fn on_gui_click_applied(event: &GuiClickAppliedEvent) {
    if matches_live_event(&event.player) {
        grid_applied(&event.player, &event.items);
    }
}

/// `menu-close` event.
pub fn on_menu_close(event: &MenuCloseEvent) {
    if matches!(event.kind, GuiKind::Free) {
        if let Some(instance) = gui_context::event_instance() {
            menu_closed(&event.player, instance);
        }
    }
}

/// `inventory-changed` event.
pub fn on_inventory_changed(event: &InventoryChangedEvent) {
    inventory_changed(&event.player, &event.changes);
}

/// `ender-chest-changed` event.
pub fn on_ender_chest_changed(event: &EnderChestChangedEvent) {
    ender_chest_changed(&event.player, &event.changes);
}

/// `<ts>` for audit lines: UTC, second precision, `YYYY-MM-DDTHH:MM:SSZ`, from server epoch millis.
pub fn iso_utc(millis: i64) -> String {
    let secs = millis.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // civil_from_days (Howard Hinnant): days since 1970-01-01 → y/m/d.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_and_view_slots_round_trip() {
        for view in 0..INV_VIEW_LEN {
            let wire = wire_of_view(view);
            assert_eq!(view_of_wire(wire), Some(view), "view {view} ↔ wire {wire}");
        }
        assert_eq!(view_of_wire(0), None, "crafting result is not mirrored");
        assert_eq!(view_of_wire(4), None, "crafting grid is not mirrored");
    }

    #[test]
    fn uuids_normalize_hyphenated_and_simple() {
        let hyphen = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(normalize_uuid(hyphen).as_deref(), Some(hyphen));
        assert_eq!(normalize_uuid("550E8400E29B41D4A716446655440000").as_deref(), Some(hyphen));
        assert_eq!(normalize_uuid("Ana"), None);
    }

    #[test]
    fn audit_timestamp_is_utc_iso() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(1_700_000_000_000), "2023-11-14T22:13:20Z");
    }

    fn stack(id: u8) -> Vec<u8> {
        vec![id]
    }

    #[test]
    fn a_slot_the_target_moved_keeps_the_target_value_over_a_stale_viewer_change() {
        // The viewer last saw slot 3 empty and put a dirt there; the target has since put a stone there.
        // Slot 5 is a change the target did not touch.
        let shadow = vec![Vec::new(); 41];
        let mut live = shadow.clone();
        live[3] = stack(1);
        let (moved, own) = split_moved(&[3, 5], &shadow, &live, &[]);
        assert_eq!(moved, vec![3], "the target's stone stands; the viewer's dirt for slot 3 is dropped");
        assert_eq!(own, vec![5], "a slot the target did not touch is written as the viewer left it");
    }

    #[test]
    fn an_untouched_mirror_writes_every_viewer_change() {
        let shadow = vec![stack(1); 41];
        let live = shadow.clone();
        let (moved, own) = split_moved(&[0, 7], &shadow, &live, &[]);
        assert!(moved.is_empty());
        assert_eq!(own, vec![0, 7]);
    }

    #[test]
    fn a_viewers_offline_edit_is_not_refused_by_the_targets_newer_value() {
        // Slot 2 is pending: the viewer edited it while the target was offline, so the live value
        // (the target's, from its join) is not a newer change to defer to.
        let shadow = vec![stack(1); 4];
        let mut live = shadow.clone();
        live[2] = stack(9);
        let (moved, own) = split_moved(&[2], &shadow, &live, &[2]);
        assert!(moved.is_empty());
        assert_eq!(own, vec![2]);
    }

    #[test]
    fn an_offline_mirror_switching_to_live_keeps_the_viewers_offline_edits() {
        let shadow = vec![stack(1); 4];
        let live = vec![stack(2), stack(2), stack(9), Vec::new()];
        // Slot 2 was edited offline by the viewer (pending): it keeps the viewer's stone.
        let pending: BTreeSet<usize> = [2].into_iter().collect();
        let (copy, shown) = refresh_copy(&shadow, &live, &pending);
        assert_eq!(copy, vec![stack(2), stack(2), stack(1), Vec::new()]);
        assert_eq!(shown, vec![0, 1, 3], "only the slots whose shown value changes are redrawn");
    }

    #[test]
    fn every_bottom_started_multi_slot_click_is_staleness_guarded() {
        assert!(multi_slot_click(CLICK_QUICK_MOVE, 81, 54));
        assert!(multi_slot_click(CLICK_PICKUP_ALL, 81, 54));
        assert!(multi_slot_click(CLICK_QUICK_CRAFT, 81, 54), "a bottom-started drag can reach the mirror");
        assert!(!multi_slot_click(CLICK_QUICK_MOVE, 10, 54), "mirror-to-bottom shift-click reads only its source");
        assert!(!multi_slot_click(CLICK_PICKUP, 81, 54));
    }

    #[test]
    fn a_failed_offline_flush_aborts_the_edit_and_every_rebase() {
        let viewers = vec!["saved".to_string(), "broken".to_string()];
        // flush_view's failure leaves shadow/pending untouched; this pins the gate ordering around it.
        let mut edited = false;
        let mut rebased = false;
        let result = edit_offline_checked(
            &viewers,
            |viewer| viewer != "broken",
            || edited = true,
            |_| rebased = true,
        );
        assert!(result.is_err(), "the failed flush rejects the external write");
        assert!(!edited, "no give/clear mutation runs after a failed flush");
        assert!(!rebased, "no re-base replaces the failed view's shadow, not even an earlier view's");
        // The pending stack itself is proven end to end by plugin_invsee's
        // `a_failed_offline_mirror_flush_aborts_invgive_and_keeps_the_pending_stack`.
    }

    #[test]
    fn a_successful_offline_flush_runs_the_edit_then_rebases_every_view() {
        let viewers = vec!["first".to_string(), "second".to_string()];
        use std::cell::RefCell;

        let calls = RefCell::new(Vec::new());
        let out = edit_offline_checked(
            &viewers,
            |viewer| {
                calls.borrow_mut().push(format!("flush {viewer}"));
                true
            },
            || {
                calls.borrow_mut().push("edit".to_string());
                7
            },
            |viewer| calls.borrow_mut().push(format!("rebase {viewer}")),
        );
        assert_eq!(out, Ok(7));
        assert_eq!(
            *calls.borrow(),
            ["flush first", "flush second", "edit", "rebase first", "rebase second"],
            "all flushes precede the mutation, and every re-base follows it"
        );
    }

    fn slots(changes: &[(usize, u8)]) -> Vec<Vec<u8>> {
        let mut v = vec![Vec::new(); 8];
        for &(slot, id) in changes {
            v[slot] = stack(id);
        }
        v
    }

    #[test]
    fn rollback_replacing_a_slot_the_viewer_took_drops_the_pending_write() {
        // The plausible stale-mirror interleaving: the viewer took the sword from slot 5
        // offline (pending empty slot), then a rollback replaced the playerdata with an
        // older backup where slot 5 holds a diamond. Flushing the pending empty slot would
        // silently overwrite the diamond; slot 6 was untouched outside and still flushes.
        let base = slots(&[(5, 1), (6, 3)]);
        let shadow = slots(&[(6, 3)]); // slot 5 taken: empty in the mirror
        let current = slots(&[(5, 2), (6, 3)]); // rollback: diamond in slot 5
        let pending: BTreeSet<usize> = [5, 6].into_iter().collect();
        let (write, dropped) = flushable_slots(&base, &current, &shadow, &pending);
        assert_eq!(dropped, vec![5], "the replaced slot is never overwritten with the stale empty");
        assert_eq!(write, vec![6], "slots the outside world did not touch still flush");
    }

    #[test]
    fn a_pending_write_converged_with_the_outside_value_still_flushes() {
        // The outside write put exactly what the viewer put: writing it is a no-op overlay.
        let base = slots(&[]);
        let shadow = slots(&[(2, 7)]);
        let current = slots(&[(2, 7)]);
        let pending: BTreeSet<usize> = [2].into_iter().collect();
        let (write, dropped) = flushable_slots(&base, &current, &shadow, &pending);
        assert_eq!(write, vec![2]);
        assert!(dropped.is_empty());
    }

    #[test]
    fn rebase_takes_outside_changes_and_drops_conflicting_pending_edits() {
        // Same rollback as above, seen at the viewer's next edit batch: slot 5 conflicts
        // (taken here, diamond outside), slot 3 changed only outside (rebased silently),
        // slot 7 is this batch's clean own edit.
        let base = slots(&[(5, 1)]);
        let shadow = slots(&[]); // viewer took slot 5's sword offline
        let current = slots(&[(3, 4), (5, 2)]);
        let mut grid = shadow.clone();
        grid[7] = stack(9);
        let pending: BTreeSet<usize> = [5].into_iter().collect();
        let reb = rebase_offline_shadow(&shadow, &base, &current, &pending, &[7], &grid);
        assert_eq!(reb.conflicts, vec![5]);
        assert_eq!(reb.accepted, vec![7]);
        assert_eq!(reb.shadow[5], stack(2), "the outside diamond stands over the stale take");
        assert_eq!(reb.shadow[3], stack(4), "the untouched outside change is taken over");
        assert_eq!(reb.resync, vec![3, 5], "both taken-over slots redraw on the viewer's grid");
    }

    #[test]
    fn rebase_drops_an_own_edit_on_a_slot_the_outside_changed() {
        // The viewer last saw slot 3 empty and put dirt there; a rollback meanwhile put
        // stone there. The viewer's dirt is dropped, never written over the stone.
        let base = slots(&[]);
        let shadow = slots(&[]);
        let current = slots(&[(3, 4)]);
        let mut grid = shadow.clone();
        grid[3] = stack(8);
        let reb = rebase_offline_shadow(&shadow, &base, &current, &BTreeSet::new(), &[3], &grid);
        assert!(reb.accepted.is_empty());
        assert_eq!(reb.conflicts, vec![3]);
        assert_eq!(reb.shadow[3], stack(4));
        assert_eq!(reb.resync, vec![3]);
    }

    #[test]
    fn rebase_without_outside_changes_accepts_every_own_edit() {
        let base = slots(&[(1, 1)]);
        let shadow = base.clone();
        let mut grid = shadow.clone();
        grid[1] = Vec::new(); // took the stack
        grid[4] = stack(6); // placed one
        let reb = rebase_offline_shadow(&shadow, &base, &base, &BTreeSet::new(), &[1, 4], &grid);
        assert_eq!(reb.accepted, vec![1, 4]);
        assert!(reb.conflicts.is_empty() && reb.resync.is_empty());
        assert_eq!(reb.shadow, shadow, "the mirror copy is untouched until the edits apply");
    }

    #[test]
    fn resolve_target_rejects_unknown_offline_names_and_uses_real_offline_uuid() {
        let real_uuid = "11111111-2222-3333-4444-555555555555";
        let online_uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

        // Online player resolves first.
        let on = resolve_target_with(
            "Alice",
            |_| Some((online_uuid.into(), "Alice".into())),
            |_| panic!("offline lookup should not run for online players"),
        );
        assert_eq!(on, Some(Target { uuid: online_uuid.into(), name: "Alice".into(), online: true }));

        // Known offline player resolves to their real host-provided UUID.
        let off = resolve_target_with(
            "Bob",
            |_| None,
            |name| (name == "Bob").then(|| (real_uuid.into(), "Bob".into())),
        );
        assert_eq!(off, Some(Target { uuid: real_uuid.into(), name: "Bob".into(), online: false }));

        // Unknown offline name is rejected (never turned into a fabricated offline-mode UUID).
        let unknown = resolve_target_with("NeverJoined", |_| None, |_| None);
        assert_eq!(unknown, None);

        // Strict UUID spelling still resolves when not found by name.
        let bare_uuid = resolve_target_with("550E8400E29B41D4A716446655440000", |_| None, |_| None);
        assert_eq!(
            bare_uuid,
            Some(Target {
                uuid: "550e8400-e29b-41d4-a716-446655440000".into(),
                name: "550e8400e29b41d4a716446655440000".into(),
                online: false,
            })
        );
    }

    #[test]
    fn resync_offline_preserves_pending_slot_base_for_rollback_conflict_detection() {
        // Viewer opens offline inventory where slot 5 holds a sword (1) and slot 3 is empty.
        let mut base = slots(&[(5, 1)]);
        // Viewer edits slot 5 offline (takes the sword -> empty).
        let mut shadow = slots(&[]);
        let pending: BTreeSet<usize> = [5].into_iter().collect();

        // External rollback modifies BOTH slot 3 (dirt = 4) and slot 5 (diamond = 2).
        let current = slots(&[(3, 4), (5, 2)]);

        // Viewer clicks slot 3, triggering resync_offline.
        let resynced = apply_resync_offline(&mut shadow, &mut base, &pending, &current);
        assert_eq!(resynced, vec![3], "only non-pending diverged slot 3 is resynced");
        assert_eq!(shadow[3], stack(4));
        assert_eq!(base[3], stack(4));
        assert_eq!(shadow[5], Vec::<u8>::new(), "pending slot 5 keeps viewer's shadow until flush");
        assert_eq!(base[5], stack(1), "pending slot 5 MUST keep its original base, not the rolled-back diamond");

        // On close or target join, flushable_slots checks pending slot 5 against base[5] (1) vs current[5] (2):
        // it must be dropped as a conflict so the rolled-back diamond is NOT overwritten with empty!
        let (write, dropped) = flushable_slots(&base, &current, &shadow, &pending);
        assert!(write.is_empty(), "rolled-back slot 5 must not be overwritten on flush");
        assert_eq!(dropped, vec![5]);
    }

    #[test]
    fn a_click_on_a_pending_slot_an_external_restore_replaced_is_refused_before_the_engine() {
        // Player-facing interleaving: offline, the viewer took slot 5's sword (1) — pending
        // empty, the stack on the viewer's cursor. A rollback then restored a diamond (2) into
        // slot 5. The viewer's next click on slot 5 (deposit the cursor stack back, or a
        // shift-click out of the slot) used to reach the engine: it consumed the cursor stack,
        // and the applied-grid rebase then dropped the slot's edit, losing the stack. The
        // precheck settles the slot first and refuses that one click instead.
        let mut base = slots(&[(5, 1)]);
        let mut shadow = slots(&[]);
        let mut pending: BTreeSet<usize> = [5].into_iter().collect();
        let current = slots(&[(5, 2)]);
        let relevant: BTreeSet<usize> = [5].into_iter().collect();

        let conflicts = apply_pending_precheck(&mut shadow, &mut base, &mut pending, &current, Some(&relevant));
        assert_eq!(conflicts, vec![5], "the replaced pending slot conflicts before the engine runs");
        assert_eq!(shadow[5], stack(2), "the restored diamond is the slot's value now");
        assert_eq!(base[5], stack(2), "the stored value is the new agreed state");
        assert!(pending.is_empty(), "the stale pending take is dropped with the settlement");

        let refused = OfflinePrecheck { diverged: Vec::new(), conflicts };
        assert!(refused.refuses(Some(&relevant)), "the deposit click is refused: the cursor stack is untouched");
        assert!(!refused.refuses(Some(&[6].into_iter().collect())), "an unrelated slot is not refused for slot 5");

        // One-shot: settling converged the mirror, so the viewer's retry click is judged on the
        // restored diamond. Depositing the cursor stack (grid 3) now swaps against it cleanly.
        assert!(
            apply_pending_precheck(&mut shadow, &mut base, &mut pending, &current, Some(&relevant)).is_empty(),
            "the retry click finds nothing left to settle"
        );
        let mut grid = shadow.clone();
        grid[5] = stack(3);
        let reb = rebase_offline_shadow(&shadow, &base, &current, &pending, &[5], &grid);
        assert_eq!(reb.accepted, vec![5], "the retry deposit lands on the restored slot");
        assert!(reb.conflicts.is_empty());
    }

    #[test]
    fn an_unrelated_click_does_not_settle_a_pending_conflict_it_cannot_touch() {
        // Same restore, but the viewer clicks slot 3 (also changed outside, not pending): the
        // non-pending resync takes slot 3 over while the pending slot 5 keeps its shadow and
        // original base, so the conflict is still there to settle when a click touches slot 5,
        // and still drops the stale pending write at flush.
        let mut base = slots(&[(5, 1)]);
        let mut shadow = slots(&[]);
        let mut pending: BTreeSet<usize> = [5].into_iter().collect();
        let current = slots(&[(3, 4), (5, 2)]);
        let relevant: BTreeSet<usize> = [3].into_iter().collect();

        assert_eq!(apply_resync_offline(&mut shadow, &mut base, &pending, &current), vec![3]);
        let conflicts = apply_pending_precheck(&mut shadow, &mut base, &mut pending, &current, Some(&relevant));
        assert!(conflicts.is_empty(), "slot 5 is not settled by a click on slot 3");
        assert_eq!(shadow[5], Vec::<u8>::new(), "pending slot 5 keeps the viewer's take");
        assert_eq!(base[5], stack(1), "pending slot 5 keeps its original base");
        assert_eq!(pending, [5].into_iter().collect());

        let (write, dropped) = flushable_slots(&base, &current, &shadow, &pending);
        assert!(write.is_empty());
        assert_eq!(dropped, vec![5], "the untouched conflict still drops at flush, never overwriting the restore");
    }

    #[test]
    fn a_pending_slot_the_outside_converged_on_rebases_so_the_inverse_take_is_accepted() {
        // The viewer deposited a stack (7) offline — pending, shadow 7 over base 1 — and the
        // outside write converged on exactly that 7. A take click inverts the stored stack onto
        // the cursor. Against the stale base the taken slot read as a conflict and the applied
        // rebase redrew the 7 under the cursor copy (a duplication); re-basing `base` on the
        // converged value first accepts the take, so the cursor stack is the only copy and the
        // flush empties the slot.
        let mut base = slots(&[(5, 1)]);
        let mut shadow = slots(&[(5, 7)]);
        let mut pending: BTreeSet<usize> = [5].into_iter().collect();
        let current = slots(&[(5, 7)]);
        let relevant: BTreeSet<usize> = [5].into_iter().collect();

        let conflicts = apply_pending_precheck(&mut shadow, &mut base, &mut pending, &current, Some(&relevant));
        assert!(conflicts.is_empty(), "convergence is not a conflict");
        assert_eq!(base[5], stack(7), "the converged value becomes the agreed base");
        assert_eq!(pending, relevant, "the pending edit stands: storage already holds it");

        let mut grid = shadow.clone();
        grid[5] = Vec::new(); // the engine took the 7 onto the cursor
        let reb = rebase_offline_shadow(&shadow, &base, &current, &pending, &[5], &grid);
        assert_eq!(reb.accepted, vec![5], "the inverse take is accepted on the converged base");
        assert!(reb.conflicts.is_empty(), "nothing is redrawn over the cursor's stack");
    }

    #[test]
    fn rebase_accepts_a_deposit_on_a_converged_pending_slot_without_losing_the_cursor_stack() {
        // Applied-grid safety net for a click whose precheck did not run: the viewer took slot
        // 4's stack offline (pending empty), the outside write converged on empty, and the
        // viewer deposits the cursor stack (8). The engine acted on the stored empty slot, so
        // the deposit stands instead of vanishing with the slot's dropped edit.
        let base = slots(&[(4, 1)]);
        let shadow = slots(&[]);
        let current = slots(&[]);
        let mut grid = shadow.clone();
        grid[4] = stack(8);
        let pending: BTreeSet<usize> = [4].into_iter().collect();
        let reb = rebase_offline_shadow(&shadow, &base, &current, &pending, &[4], &grid);
        assert_eq!(reb.accepted, vec![4]);
        assert!(reb.conflicts.is_empty());
        assert_eq!(reb.shadow[4], Vec::<u8>::new(), "the mirror copy is untouched until the deposit applies");
    }

    #[test]
    fn rebase_still_drops_a_deposit_on_a_pending_slot_the_outside_replaced() {
        // The post-engine safety net unchanged: with no precheck settlement, a deposit (8) on a
        // pending slot the outside replaced with a diamond (2) is dropped and the diamond
        // redrawn — the precheck exists so the cursor stack never reaches this point.
        let base = slots(&[(4, 1)]);
        let shadow = slots(&[]);
        let current = slots(&[(4, 2)]);
        let mut grid = shadow.clone();
        grid[4] = stack(8);
        let pending: BTreeSet<usize> = [4].into_iter().collect();
        let reb = rebase_offline_shadow(&shadow, &base, &current, &pending, &[4], &grid);
        assert!(reb.accepted.is_empty());
        assert_eq!(reb.conflicts, vec![4]);
        assert_eq!(reb.shadow[4], stack(2), "the restored diamond stands over the dropped deposit");
        assert_eq!(reb.resync, vec![4]);
    }

    #[test]
    fn a_multi_slot_click_is_refused_when_any_pending_slot_was_replaced_externally() {
        // Collect / bottom shift-click / quick-craft / drag can reach every mirror slot, so
        // their precheck settles all pending slots: slot 5 (taken offline, restored outside)
        // conflicts and refuses the whole click before anything distributes onto it, while the
        // clean pending slot 6 is untouched and a later single click on it still lands.
        let mut base = slots(&[(5, 1), (6, 3)]);
        let mut shadow = slots(&[(6, 3)]);
        let mut pending: BTreeSet<usize> = [5, 6].into_iter().collect();
        let current = slots(&[(5, 2), (6, 3)]);

        let conflicts = apply_pending_precheck(&mut shadow, &mut base, &mut pending, &current, None);
        assert_eq!(conflicts, vec![5]);
        assert_eq!(shadow[5], stack(2));
        assert_eq!(pending, [6].into_iter().collect(), "the clean pending slot keeps its edit");
        let refused = OfflinePrecheck { diverged: Vec::new(), conflicts };
        assert!(refused.refuses(None), "the multi-slot click is refused whole");
        assert!(
            !refused.refuses(Some(&[6].into_iter().collect())),
            "a single click on the clean pending slot is judged on its own slot"
        );

        // Converged-only pending slots do not refuse a multi-slot click: the settlement re-bases
        // them and the distribution inverts the stored stacks.
        let mut base = slots(&[(6, 9)]);
        let mut shadow = slots(&[(6, 3)]);
        let mut pending: BTreeSet<usize> = [6].into_iter().collect();
        let current = slots(&[(6, 3)]);
        let conflicts = apply_pending_precheck(&mut shadow, &mut base, &mut pending, &current, None);
        assert!(conflicts.is_empty());
        assert_eq!(base[6], stack(3));
        assert!(!OfflinePrecheck { diverged: Vec::new(), conflicts }.refuses(None));
    }
}
