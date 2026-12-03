//! Windows-only Steam 1.163 GUI construction and shop hook.

mod logic;

use self::logic::{apply_placements, can_offer, entries, Entry, Grid};
use crate::config::Placement;
use crate::Ammo;
use highfleet::v1_163::{EscadraString, Gui, Node, Profile};
use patchy::{
    CallBridge, DetourSite, FlagPolicy, KeepReturn, PatchSession, ProcessModule, StackAlignment,
    Trampoline,
};
use std::error::Error;
use std::ffi::{c_char, c_void, CString};
use std::sync::OnceLock;

// Verified Steam 1.163 RVAs.
const HOOK_RVA: usize = 0x1fbc34;
// MOV RAX,[RDI]; XOR EDX,EDX; MOV RCX,RDI; CALL [RAX+0xB0] (first room Relink).
const RELINK_SPAN_LEN: usize = 14;

type Allocate = unsafe extern "system" fn(usize) -> *mut c_void;
type Construct = unsafe extern "system" fn(*mut c_void, u8) -> *mut Gui;
type CopyString =
    unsafe extern "system" fn(*mut EscadraString, *const c_char, usize) -> *mut EscadraString;
type Initialize = unsafe extern "system" fn(
    *mut Gui,
    *const c_char,
    f32,
    f32,
    f32,
    f32,
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
    f32,
);
type Add = unsafe extern "system" fn(*mut Node, *mut Node, *mut Node, u8) -> u8;
type Load = unsafe extern "system" fn(*mut Gui);
type LoadMedia = unsafe extern "system" fn(*mut c_void, *const c_char) -> *mut c_void;
type BuildPanel = unsafe extern "system" fn(
    *const c_char,
    *const c_char,
    *const [f32; 2],
    *mut Gui,
    f32,
    *const [f32; 2],
    i32,
);
type Destroy = unsafe extern "system" fn(*mut Gui, u32) -> *mut c_void;
type GetProfile = unsafe extern "system" fn() -> *mut Profile;
type Quantity = unsafe extern "system" fn(*mut c_void, *const c_char) -> i32;
type LayoutText = unsafe extern "system" fn(*mut Gui, *const EscadraString);
type ResetGuiStrings = unsafe extern "system" fn(*mut Gui);

// Box of the native `SUPPLIES_AMMO_ICON` tooltip child, as `Gui_BuildBuyAmmoPanel` passes it.
const TOOLTIP_WIDTH: f32 = 85.0;
const TOOLTIP_HEIGHT: f32 = 140.0;
/// The grid sits at the top of the room, so the box hangs below its row.
/// Half a row (18 px) plus half a box (70 px) plus a 4 px gap, in room units.
const TOOLTIP_DROP_UNITS: f32 = 13.14;
/// Shelf art used when a record does not name one.
const DEFAULT_SHELF_ART: &str = "supplies_FAB-100";

struct State {
    entries: Vec<Entry>,
    allocate: Allocate,
    construct: Construct,
    copy_string: CopyString,
    initialize: Initialize,
    get_profile: GetProfile,
    city_quantity: Quantity,
    player_quantity: Quantity,
    reset_gui_strings: ResetGuiStrings,
    build_panel: BuildPanel,
    load_media: LoadMedia,
    media: usize,
    // Global locations are resolved once, then read at each shop construction.
    city: usize,
    width: usize,
    height: usize,
}
static STATE: OnceLock<State> = OnceLock::new();

/// # Safety
/// Only call for the verified Steam 1.163 executable before gameplay starts.
pub unsafe fn patch(
    session: &mut PatchSession,
    module: ProcessModule,
    vanilla: &[Ammo],
    configured: &[Ammo],
    placements: &[Option<Placement>],
) -> Result<(), Box<dyn Error>> {
    let mut entries = entries(vanilla, configured);
    apply_placements(&mut entries, placements);
    if entries.is_empty() {
        log::info!("Custom ammo grid not installed: no eligible custom ammo definitions");
        return Ok(());
    }

    let address = module.resolve_rva(HOOK_RVA)?;

    let state = State {
        entries,
        allocate: std::mem::transmute::<usize, Allocate>(module.resolve_rva(0x334094)?),
        construct: std::mem::transmute::<usize, Construct>(module.resolve_rva(0x12a910)?),
        copy_string: std::mem::transmute::<usize, CopyString>(module.resolve_rva(0x56e0)?),
        initialize: std::mem::transmute::<usize, Initialize>(module.resolve_rva(0x16a350)?),
        get_profile: std::mem::transmute::<usize, GetProfile>(module.resolve_rva(0x292a90)?),
        city_quantity: std::mem::transmute::<usize, Quantity>(module.resolve_rva(0xf0060)?),
        player_quantity: std::mem::transmute::<usize, Quantity>(module.resolve_rva(0x28c460)?),
        reset_gui_strings: std::mem::transmute::<usize, ResetGuiStrings>(
            module.resolve_rva(0x15cc30)?,
        ),
        build_panel: std::mem::transmute::<usize, BuildPanel>(module.resolve_rva(0x1cc2a0)?),
        load_media: std::mem::transmute::<usize, LoadMedia>(module.resolve_rva(0x170230)?),
        media: module.resolve_rva(0x3a119e8)?,
        city: module.resolve_rva(0x3a11940)?,
        width: module.resolve_rva(0x3a158fc)?,
        height: module.resolve_rva(0x3a13e5c)?,
    };

    log::info!(
        "Preparing 1.163 city-shop grid for {} custom ammo definitions",
        state.entries.len()
    );

    STATE
        .set(state)
        .map_err(|_| "custom ammo shop hook was already prepared")?;
    session.detour_trampoline(address, RELINK_SPAN_LEN, |detour| Ok(trampoline(&detour)))?;

    Ok(())
}

/// Appends the custom entries, then runs the displaced Relink call before resuming.
///
/// # Safety
/// The displaced instructions must be replayable verbatim at the trampoline.
unsafe fn trampoline(detour: &DetourSite) -> Trampoline {
    let mut code = Trampoline::new();
    // Interior site: RSP is 16-byte aligned; RDI is the supplies-room GUI.
    // The replayed XOR sets flags and no incoming flags are consumed at the continuation.
    code.call(CallBridge {
        callback: append_entries as *const (),
        incoming_stack: StackAlignment::Aligned16,
        flags: FlagPolicy::KeepProduced,
        keep_return: KeepReturn::Neither,
        before_call: &[0x48, 0x89, 0xf9],
        after_call: &[],
    });
    // No relative branches or RIP-relative operands in these displaced instructions.
    detour.replay_verbatim(&mut code);
    detour.resume(&mut code);
    code
}

unsafe extern "system" fn append_entries(room: *mut Gui) {
    // A Rust panic must never unwind through the game's C++ frames.
    if std::panic::catch_unwind(|| unsafe { build(room) }).is_err() {
        log::error!("Custom ammo shop construction panicked; leaving the native shop intact");
    }
}

unsafe fn build(room: *mut Gui) {
    let Some(state) = STATE.get() else { return };

    if room.is_null() {
        log::warn!("Custom ammo grid skipped: supplies-room hook received a null room");
        return;
    }

    let city = (state.city as *const *mut c_void).read();
    let profile = (state.get_profile)();
    if city.is_null() || profile.is_null() {
        log::warn!("Custom ammo grid skipped: city={city:p}, profile={profile:p}");
        return;
    }

    let width = (state.width as *const i32).read();
    let height = (state.height as *const i32).read();
    let cash = (*profile).cash;
    log::info!(
        "Building custom ammo grid: definitions={}, viewport={}x{}, cash={}, room={:p}, name={:?}, state={}, position=({}, {}), stage={}, opacity={}",
        state.entries.len(), width, height, cash, room, (*room).identifier.get_string(),
        (*room).base.base.state, (*room).base.position_x, (*room).base.position_y,
        (*room).base.stage, (*room).base.opacity,
    );
    let Some(grid) = Grid::new(width, height) else {
        log::warn!("Custom ammo grid skipped: unsupported viewport size {width}x{height}");
        return;
    };

    let mut count = 0;
    let mut unavailable = 0;
    let mut rejected = 0;
    for entry in &state.entries {
        let stock = (state.city_quantity)(city, entry.item.as_ptr());
        let owned = (state.player_quantity)(profile.cast(), entry.item.as_ptr());
        if !can_offer(stock, owned, entry.price, cash) {
            if stock == 0 && owned == 0 {
                unavailable += 1;
                log::info!(
                    "Custom ammo {:?}: no button created (city stock=0, player owned=0); loading a definition does not add stock to an existing campaign",
                    entry.item,
                );
            } else {
                rejected += 1;
                log::warn!(
                    "Custom ammo {:?}: no button created (native transaction safety check failed: city stock={}, player owned={}, price={}, cash={})",
                    entry.item, stock, owned, entry.price, cash,
                );
            }
            continue;
        }

        if let Some(placement) = entry.placement.clone() {
            let depth = placement.depth;
            if !(0.5..=4.0).contains(&depth) || !placement.position.iter().all(|v| v.is_finite()) {
                log::warn!(
                    "Custom ammo {:?}: invalid shelf placement, using the grid",
                    entry.item
                );
            } else {
                let media = (state.media as *const usize).read();
                // An empty `shop_art` means "hover target only": build with the
                // shared crate, then hide its sprite and widen the pick box.
                let invisible = placement
                    .art
                    .as_deref()
                    .is_some_and(|art| art.trim().is_empty());
                let art = if invisible {
                    DEFAULT_SHELF_ART
                } else {
                    placement.art.as_deref().unwrap_or(DEFAULT_SHELF_ART)
                };
                let art_c = CString::new(art).unwrap_or_default();
                let loaded = (state.load_media)(media as *mut c_void, art_c.as_ptr());
                let art_c = if loaded.is_null() {
                    log::warn!(
                        "Custom ammo {:?}: shelf art {art:?} is not a known animation, using {DEFAULT_SHELF_ART:?}",
                        entry.item,
                    );
                    CString::new(DEFAULT_SHELF_ART).unwrap_or_default()
                } else {
                    art_c
                };
                // The builder computes pos = screen / 7 * depth + anchor; a zero
                // anchor makes the screen value equal the requested room position.
                let screen = [
                    placement.position[0] * 7.0 / depth,
                    placement.position[1] * 7.0 / depth,
                ];
                (state.build_panel)(
                    entry.item.as_ptr(),
                    art_c.as_ptr(),
                    &screen,
                    room,
                    depth,
                    &[0.0, 0.0],
                    1,
                );
                if invisible {
                    hide_shelf_panel(room, &entry.item);
                }
                count += 1;
                log::info!(
                    "Custom ammo {:?}: shelf panel at {:?}, depth {depth}, art {art:?}{}",
                    entry.item,
                    placement.position,
                    if invisible { " (hover only)" } else { "" },
                );
                continue;
            }
        }

        let Some((x, y, button_width, button_height)) = grid.native_bounds(count) else {
            log::warn!("Custom ammo grid is full; remaining entries do not fit this viewport");
            break;
        };

        let label =
            CString::new(format!("{} | ${} | {}", entry.title, entry.price, stock)).unwrap();
        let memory = (state.allocate)(std::mem::size_of::<Gui>());
        if memory.is_null() {
            log::error!("Custom ammo grid allocation failed for {:?}", entry.item);
            break;
        }

        let button = (state.construct)(memory, 0);
        // Match native order: construct, attach, initialize, load. Parent owns the node.
        let vtable = (*room).base.base.base.base.vtable as *const usize;
        let add: Add = std::mem::transmute(*vtable.add(0x50 / 8));
        if add(room.cast(), button.cast(), std::ptr::null_mut(), 0) == 0 {
            // Node::add rejects an already-owned node without taking ownership.
            if (*button).base.base.master.target.is_null() {
                let vtable = (*button).base.base.base.base.vtable as *const usize;
                let destroy: Destroy = std::mem::transmute(*vtable);
                destroy(button, 1);
            }

            log::error!("Failed to attach a custom ammo button to the supplies room");
            break;
        }

        (state.initialize)(
            button,
            c"SUPPLIES_AMMO".as_ptr(),
            x,
            y,
            button_width,
            button_height,
            label.as_ptr(),
            c"gui_std".as_ptr(),
            c"gui_std_focus".as_ptr(),
            c"gui_std_click".as_ptr(),
            c"dinpro_14_bold".as_ptr(),
            1.0,
        );

        (state.copy_string)(
            &raw mut (*button).gui_s1,
            entry.item.as_ptr(),
            entry.item.as_bytes().len(),
        );

        // Above room masks/foreground (+2) and receipt (+3), below BUY_PNL (0x44).
        // This is an intentional foreground grid, not part of the illustrated shelf.
        (*button).base.stage += 4;

        let vtable = (*button).base.base.base.base.vtable as *const usize;
        let load: Load = std::mem::transmute(*vtable.add(0x88 / 8));
        load(button);

        // Native hover tooltip: the shelf markup with the city stock appended.
        let markup = format!("{}{stock} ", entry.tooltip);
        if !add_tooltip(state, button, &markup) {
            log::warn!(
                "Custom ammo {:?}: button created without its hover tooltip",
                entry.item
            );
        }
        log::info!(
            "Created custom ammo button {:?}: city stock={}, player owned={}, button={:p}, parent={:p}, state={}, position=({}, {}), native size=({}, {}), stage={} (room stage={}), opacity={}, clickable={}, text={:?}, font={:?}",
            entry.item, stock, owned, button, (*button).base.base.master.target,
            (*button).base.base.state, (*button).base.position_x, (*button).base.position_y,
            button_width, button_height, (*button).base.stage, (*room).base.stage, (*button).base.opacity,
            (*button).clickable, (*button).text.get_string(), (*button).font.get_string(),
        );
        count += 1;
    }

    log::info!(
        "Custom ammo grid result: created={count}, unavailable={unavailable}, rejected={rejected}, configured={}",
        state.entries.len(),
    );
    // The displaced native room Relink call runs next, registering the new children too.
}

/// Adds the native hover tooltip under a custom ammo button.
///
/// This is the `SUPPLIES_AMMO_ICON` child that `Gui_BuildBuyAmmoPanel`
/// (`0x1401cc2a0`) adds to a vanilla shelf panel.
/// While the cursor is over an element named `SUPPLIES_AMMO`, the game raises
/// the opacity of every child of that element, and it lowers it on leave.
/// The button already carries that name, so the tooltip needs no hook.
///
/// # Safety
/// `button` is a live custom ammo button on the game thread.
/// Hide the newest shelf panel built for `item` and size its pick box to the
/// tooltip rectangle, so only the hover overlay is visible.
///
/// # Safety
/// `room` is the live supplies-room GUI; the panel was just built by the native
/// builder as one of its direct children.
unsafe fn hide_shelf_panel(room: *mut Gui, item: &CString) {
    let name = match item.to_str() {
        Ok(name) => name,
        Err(_) => return,
    };
    let head = *((room as *const u8).add(0x100) as *const usize);
    if head == 0 {
        return;
    }
    let mut node = *(head as *const usize);
    let mut guard = 0;
    while node != 0 && node != head && guard < 64 {
        guard += 1;
        let child = *((node as *const u8).add(0x10) as *const usize) as *mut Gui;
        node = *(node as *const usize);
        if child.is_null() || (*child).identifier.get_string() != "SUPPLIES_AMMO" {
            continue;
        }
        if (*child).gui_s1.get_string() != name {
            continue;
        }
        let panel = child as *mut u8;
        let begin = *(panel.add(0x8c0) as *const usize);
        let end = *(panel.add(0x8c8) as *const usize);
        if begin != 0 && end >= begin && end - begin <= 0x1000 {
            let mut cursor = begin;
            while cursor + 8 <= end {
                let sprite = *(cursor as *const usize);
                cursor += 8;
                if sprite == 0 {
                    continue;
                }
                let sprite = sprite as *mut f32;
                sprite.byte_add(0x68).write_unaligned(0.0);
                sprite.byte_add(0x6c).write_unaligned(0.0);
                sprite.byte_add(0x58).write_unaligned(1.0e6);
                sprite.byte_add(0x5c).write_unaligned(1.0e6);
            }
        }
        let width = TOOLTIP_WIDTH / 7.0;
        let height = TOOLTIP_HEIGHT / 7.0;
        let radius = (width * width + height * height).sqrt() / 2.0;
        (panel.add(0x20c) as *mut f32).write_unaligned(radius);
        (panel.add(0x218) as *mut f32).write_unaligned(width);
        (panel.add(0x21c) as *mut f32).write_unaligned(height);
        return;
    }
    log::warn!("Custom ammo {name:?}: hover-only panel not found after building");
}

unsafe fn add_tooltip(state: &State, button: *mut Gui, markup: &str) -> bool {
    let memory = (state.allocate)(std::mem::size_of::<Gui>());
    if memory.is_null() {
        log::error!("Custom ammo tooltip allocation failed");
        return false;
    }

    let tooltip = (state.construct)(memory, 0);
    // Match native order: construct, attach, initialize, load. Parent owns the node.
    let vtable = (*button).base.base.base.base.vtable as *const usize;
    let add: Add = std::mem::transmute(*vtable.add(0x50 / 8));
    if add(button.cast(), tooltip.cast(), std::ptr::null_mut(), 0) == 0 {
        // Node::add rejects an already-owned node without taking ownership.
        if (*tooltip).base.base.master.target.is_null() {
            let vtable = (*tooltip).base.base.base.base.vtable as *const usize;
            let destroy: Destroy = std::mem::transmute(*vtable);
            destroy(tooltip, 1);
        }

        log::error!("Failed to attach a custom ammo tooltip to its button");
        return false;
    }

    (state.initialize)(
        tooltip,
        c"SUPPLIES_AMMO_ICON".as_ptr(),
        0.0,
        0.0,
        TOOLTIP_WIDTH,
        TOOLTIP_HEIGHT,
        c"".as_ptr(),
        c"gui_std".as_ptr(),
        c"gui_std_focus".as_ptr(),
        c"gui_std_click".as_ptr(),
        c"flash_large".as_ptr(),
        1.0,
    );

    // Hang the box below the row: written after the initializer, which sets the
    // position itself.
    (*tooltip).base.position_y = TOOLTIP_DROP_UNITS;

    // Hidden until hover, and never a pick target of its own.
    (*tooltip).base.focusable = 0;
    (*tooltip).base.opacity = 0.0;
    (*tooltip).base.mesh_render = 1;
    (*tooltip).base.mesh_color = 0x7700_0000;

    // The rich grid is the only text renderer here; `text` stays empty.
    // `Gui_LayoutText` frees its input with the game's allocator, so the string is
    // built with the game's own copy routine into a buffer that is never dropped.
    let mut text = [0u8; std::mem::size_of::<EscadraString>()];
    (state.copy_string)(
        text.as_mut_ptr() as *mut EscadraString,
        markup.as_ptr().cast(),
        markup.len(),
    );
    let vtable = (*tooltip).base.base.base.base.vtable as *const usize;
    let layout: LayoutText = std::mem::transmute(*vtable.add(0x2d8 / 8));
    layout(tooltip, text.as_ptr() as *const EscadraString);

    let vtable = (*tooltip).base.base.base.base.vtable as *const usize;
    let load: Load = std::mem::transmute(*vtable.add(0x88 / 8));
    load(tooltip);
    // Native clears the skin names after loading the shelf tooltip.
    (state.reset_gui_strings)(tooltip);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_appends_entries_before_replaying_the_installer_snapshot() {
        let address = 0x140000000 + HOOK_RVA;
        let trampoline_address = address + 0x10000;
        let snapshot = [0xcc; RELINK_SPAN_LEN];
        let bytes = unsafe { trampoline(&DetourSite::new(RELINK_SPAN_LEN)) }
            .into_plan()
            .unwrap()
            .build_for_site(trampoline_address, &snapshot, address + snapshot.len())
            .unwrap();

        let (call, rest) = bytes.split_at(bytes.len() - snapshot.len() - 5);
        let callback = (append_entries as *const () as usize).to_le_bytes();
        assert!(call
            .windows(callback.len())
            .any(|window| window == callback));
        assert_eq!(&rest[..snapshot.len()], snapshot);
        assert_eq!(rest[snapshot.len()], 0xe9);
        let displacement = i32::from_le_bytes(rest[snapshot.len() + 1..].try_into().unwrap());
        assert_eq!(
            (trampoline_address + bytes.len()) as i64 + displacement as i64,
            (address + snapshot.len()) as i64
        );
    }
}
