//! Per-ammo shot pattern: several shells per trigger pull and a configurable muzzle spread.
//!
//! `FireShell` spawns exactly one projectile per call, so a shotgun is that call repeated.
//! The mod detours the function entry and, when the selected ammo asks for more than one pellet, runs the untouched `FireShell` once per extra pellet before letting the vanilla call continue.
//! Every pellet is the ammo's own shell: same spawn case, speed, damage, tracer and projectile logic.
//! The gun still spends one round and one cooldown tick per trigger pull.
//! The nested calls re-enter the same entry hook, so a flag keeps them from recursing.
//!
//! The spread is vanilla's own random deviation.
//! `Body_InitializeCannonShell` rotates the fire direction by `Random_Float(-spread, +spread)`, and every plain-shell case passes a hardcoded `0.05` (37/57/100 mm) or `0.02` (the rest).
//! The hook replaces that argument, so every pellet of a shotgun is deflected independently inside the configured cone, and a single-shell ammo gets the same treatment.
//!
//! The extra pellets are silent: the game's own sound switch is cleared around the loop, so one trigger pull is still one bang.
//! Their muzzle flashes and recoil are not suppressed (a shotgun blast is loud and kicks).
//!
//! Sites, both versions checked against their Ghidra programs:
//!
//! ```text
//! Steam 1.163                                 Steam 1.151
//! 1400300d0 entry, 15 bytes                   1400307f0 entry, 11 bytes
//! 140052c20 MOVSS XMM2,[RSP+0x160]            1400504ae MOVSS XMM2,[RSP+0x160]
//! 1403c0e22 sound switch                      1403910f2 sound switch
//! ```
//!
//! The entry hook replays the stolen prologue, so the original function still starts with the register spill and stack frame that vanilla expects.
//! At a function entry `RSP` is 8 mod 16, hence the `SUB RSP,8` before the bridge.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use patchy::{Condition, PatchSession, ProcessModule, ReturnType, Trampoline};

#[cfg(feature = "1_151")]
use highfleet::v1_151::Body;
#[cfg(not(feature = "1_151"))]
use highfleet::v1_163::Body;

use crate::Ammo;

/// A two-component vector, as `FireShell` receives its firing direction.
/// The hook only forwards the pointer, so nothing here is ever read or written.
#[repr(C)]
#[derive(Clone, Copy)]
struct Vec2 {
    x: f32,
    y: f32,
}

/// Optional per-ammo overrides. `None` keeps the vanilla behaviour.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Settings {
    /// Shells spawned by one trigger pull. `0` and `1` both mean one shell.
    pub pellets: Option<u32>,
    /// Half-angle of the random direction deviation in radians, exactly like the game's own spread argument.
    pub spread: Option<f32>,
}

/// Which hook groups the configured values need.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Enabled {
    pub pellets: bool,
    pub spread: bool,
}

impl Enabled {
    pub fn any(self) -> bool {
        self.pellets || self.spread
    }
}

/// A configured entry with every value resolved.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Resolved {
    pellets: u32,
    spread: Option<f32>,
}

struct Pattern {
    /// The ammo vector the game indexes; stable for the process lifetime.
    base: usize,
    stride: usize,
    ammos: Vec<Resolved>,
}

static PATTERN: OnceLock<Mutex<Pattern>> = OnceLock::new();

fn with_pattern<T>(f: impl FnOnce(&Pattern) -> T) -> Option<T> {
    PATTERN.get().map(|pattern| {
        let guard = pattern.lock().unwrap_or_else(|poison| poison.into_inner());
        f(&guard)
    })
}

/// Pellets configured for the ammo at position `index`.
fn pellets_for(index: usize) -> Option<u32> {
    with_pattern(|pattern| pattern.ammos.get(index).map(|entry| entry.pellets)).flatten()
}

/// Configured spread for the ammo record at `pointer`.
fn spread_for(pointer: usize) -> Option<f32> {
    with_pattern(|pattern| {
        let offset = pointer.checked_sub(pattern.base)?;
        if offset % pattern.stride != 0 {
            return None;
        }
        pattern
            .ammos
            .get(offset / pattern.stride)
            .and_then(|entry| entry.spread)
    })
    .flatten()
}

/// Resolves every ammo that opts in.
/// Called before the ammo vector is handed to the game, so the stored keys stay valid.
///
/// Values are taken as written; only a non-finite spread falls back to vanilla, like the other numeric fields in this mod.
pub fn configure(ammos: &[Ammo], settings: &[Settings]) -> Enabled {
    assert_eq!(ammos.len(), settings.len());
    let mut enabled = Enabled::default();
    let mut resolved = Vec::with_capacity(settings.len());

    for (index, (ammo, settings)) in ammos.iter().zip(settings).enumerate() {
        let pellets = match settings.pellets {
            None | Some(0) | Some(1) => {
                if settings.pellets == Some(0) {
                    log::warn!("Ammo entry {index}: pellets 0 is treated as one shell");
                }
                1
            }
            Some(pellets) => {
                // A full-battle body array has 15 000 slots; a few dozen extra
                // bodies per shot is still sane, hundreds are not.
                if pellets > 64 {
                    log::warn!(
                        "Ammo entry {index}: pellets {pellets} spawns that many bodies per shot; \
                         the game may stall"
                    );
                }
                pellets
            }
        };
        let spread = match settings.spread {
            Some(value) if value.is_finite() => Some(value),
            Some(_) => {
                log::warn!("Ammo entry {index}: spread is not finite; keeping vanilla");
                None
            }
            None => None,
        };

        if pellets > 1 || spread.is_some() {
            log::info!(
                "Ammo entry {index} ({}): {pellets} shell(s) per shot, spread {}",
                ammo.item_name.get_string(),
                spread.map_or("vanilla".to_owned(), |value| format!("{value} rad")),
            );
        }
        enabled.pellets |= pellets > 1;
        enabled.spread |= spread.is_some();
        resolved.push(Resolved { pellets, spread });
    }

    let base = ammos.as_ptr() as usize;
    let stride = std::mem::size_of::<Ammo>();
    *PATTERN
        .get_or_init(|| {
            Mutex::new(Pattern {
                base,
                stride,
                ammos: Vec::new(),
            })
        })
        .lock()
        .unwrap_or_else(|poison| poison.into_inner()) = Pattern {
        base,
        stride,
        ammos: resolved,
    };
    enabled
}

/// Values the entry trampoline saves before it calls the Rust side.
///
/// The fields are written by straight-line generated code, so they are atomics to keep the access well-defined.
#[repr(C)]
struct Context {
    body: AtomicUsize,        // +0x00 RCX
    dir: AtomicUsize,         // +0x08 RDX
    index: AtomicUsize,       // +0x10 R8
    side: AtomicUsize,        // +0x18 R9
    entry_stack: AtomicUsize, // +0x20 the hook point's RSP
}

impl Context {
    const fn new() -> Self {
        Self {
            body: AtomicUsize::new(0),
            dir: AtomicUsize::new(0),
            index: AtomicUsize::new(0),
            side: AtomicUsize::new(0),
            entry_stack: AtomicUsize::new(0),
        }
    }
}

static CONTEXT: Context = Context::new();
/// Set while the entry hook is spawning the extra pellets.
static EXTRAS: AtomicBool = AtomicBool::new(false);
/// Original `FireShell` entry, resolved during installation.
static FIRE_SHELL: AtomicUsize = AtomicUsize::new(0);
/// Address of the byte `playSFXSound_` checks before playing anything.
static SOUND_SWITCH: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "1_151")]
const ENTRY_RVA: usize = 0x307f0;
#[cfg(not(feature = "1_151"))]
const ENTRY_RVA: usize = 0x300d0;

/// `MOV RAX,RSP` / stash the argument homes, exactly as vanilla starts.
#[cfg(feature = "1_151")]
const ENTRY_STOLEN: &[u8] = &[
    0x48, 0x8b, 0xc4, // MOV RAX,RSP
    0x48, 0x89, 0x58, 0x20, // MOV [RAX+0x20],RBX
    0x48, 0x89, 0x50, 0x10, // MOV [RAX+0x10],RDX
];
#[cfg(not(feature = "1_151"))]
const ENTRY_STOLEN: &[u8] = &[
    0x48, 0x8b, 0xc4, // MOV RAX,RSP
    0x44, 0x89, 0x48, 0x20, // MOV [RAX+0x20],R9D
    0x48, 0x89, 0x50, 0x10, // MOV [RAX+0x10],RDX
    0x48, 0x89, 0x48, 0x08, // MOV [RAX+0x8],RCX
];

#[cfg(feature = "1_151")]
const SPREAD_RVA: usize = 0x504ae;
#[cfg(not(feature = "1_151"))]
const SPREAD_RVA: usize = 0x52c20;
const SPREAD_ORIGINAL: &[u8] = &[0xf3, 0x0f, 0x10, 0x94, 0x24, 0x60, 0x01, 0x00, 0x00];

#[cfg(feature = "1_151")]
const SOUND_SWITCH_RVA: usize = 0x3910f2;
#[cfg(not(feature = "1_151"))]
const SOUND_SWITCH_RVA: usize = 0x3c0e22;

/// Where `FireShell` keeps its incoming stack arguments, relative to the function entry's `RSP` (the hook point).
/// They sit above the four register homes: argument 5 is the first stack slot at `+0x28`.
/// 1.151's seventh argument is the last one; 1.163 adds `suppress_sfx`.
#[cfg(feature = "1_151")]
const STACK_ARGUMENTS: (usize, usize, usize) = (0x28, 0x30, 0x38);
#[cfg(not(feature = "1_151"))]
const STACK_ARGUMENTS: (usize, usize, usize, usize) = (0x28, 0x30, 0x38, 0x40);

/// `SUB RSP,8` / `ADD RSP,8`.
const SUB_RSP_8: [u8; 4] = [0x48, 0x83, 0xec, 0x08];
const ADD_RSP_8: [u8; 4] = [0x48, 0x83, 0xc4, 0x08];
/// `MOV RCX,RDI`.
const MOV_RCX_RDI: [u8; 3] = [0x48, 0x89, 0xf9];
/// `CMP RAX,-1`, the "no override" sentinel.
const CMP_RAX_MINUS_ONE: [u8; 4] = [0x48, 0x83, 0xf8, 0xff];
/// `MOVD XMM2,EAX`.
const MOVD_XMM2_EAX: [u8; 4] = [0x66, 0x0f, 0x6e, 0xd0];

/// Straight-line stores of the entry arguments into [`CONTEXT`].
///
/// The entry stack is captured before the bridge changes `RSP`, so the bridge's own frame size never enters the arithmetic.
fn context_prefix() -> Vec<u8> {
    let mut prefix = Vec::with_capacity(16);
    // MOV R10,<&CONTEXT>
    prefix.extend_from_slice(&[0x49, 0xba]);
    prefix.extend_from_slice(&(std::ptr::addr_of!(CONTEXT) as usize).to_le_bytes());
    prefix.extend_from_slice(&[0x49, 0x89, 0x62, 0x20]); // MOV [R10+0x20],RSP
    prefix
}

fn context_stores() -> Vec<u8> {
    let mut setup = Vec::with_capacity(32);
    // MOV RAX,<&CONTEXT>
    setup.extend_from_slice(&[0x48, 0xb8]);
    setup.extend_from_slice(&(std::ptr::addr_of!(CONTEXT) as usize).to_le_bytes());
    setup.extend_from_slice(&[0x48, 0x89, 0x08]); // MOV [RAX],RCX
    setup.extend_from_slice(&[0x48, 0x89, 0x50, 0x08]); // MOV [RAX+8],RDX
    setup.extend_from_slice(&[0x4c, 0x89, 0x40, 0x10]); // MOV [RAX+0x10],R8
    setup.extend_from_slice(&[0x4c, 0x89, 0x48, 0x18]); // MOV [RAX+0x18],R9
    setup.extend_from_slice(&[0x48, 0x89, 0xc1]); // MOV RCX,RAX
    setup
}

fn entry_trampoline(address: usize) -> Trampoline {
    let mut code = Trampoline::new();
    code.bytes(ENTRY_STOLEN);
    code.bytes(&context_prefix());
    code.bytes(&SUB_RSP_8);
    code.preserved_call(
        spawn_pellets as *const (),
        &context_stores(),
        &[],
        ReturnType::None,
    );
    code.bytes(&ADD_RSP_8);
    code.relative_jump(address + ENTRY_STOLEN.len());
    code
}

fn spread_trampoline(address: usize) -> Trampoline {
    let mut code = Trampoline::new();
    // Replay the vanilla load first: the bridge saves and restores XMM2, so a
    // shot without an override keeps the game's own half-angle.
    code.bytes(SPREAD_ORIGINAL);
    let vanilla = code.new_label();
    code.preserved_call(
        spread_bits as *const (),
        &MOV_RCX_RDI,
        &CMP_RAX_MINUS_ONE,
        ReturnType::Rax,
    );
    code.jump_if(Condition::Equal, vanilla);
    code.bytes(&MOVD_XMM2_EAX);
    code.bind(vanilla).unwrap();
    code.relative_jump(address + SPREAD_ORIGINAL.len());
    code
}

/// The configured spread as `f32` bits, or `-1` when this ammo keeps vanilla.
unsafe extern "C" fn spread_bits(ammo: *const Ammo) -> i64 {
    match spread_for(ammo as usize) {
        Some(spread) => i64::from(spread.to_bits()),
        None => -1,
    }
}

/// `FireShell(*mut Body, *const Vec2, i32, i32, u8, u64, f32[, i32]) -> u8`.
#[cfg(feature = "1_151")]
type FireShell = unsafe extern "C" fn(*mut Body, *const Vec2, i32, i32, u8, u64, f32) -> u8;
#[cfg(not(feature = "1_151"))]
type FireShell = unsafe extern "C" fn(*mut Body, *const Vec2, i32, i32, u8, u64, f32, i32) -> u8;

/// Entry hook: spawns the extra pellets of a shotgun ammo.
unsafe extern "C" fn spawn_pellets(context: *const Context) {
    // SAFETY: the trampoline passes `&CONTEXT`, which is never freed.
    let Some(context) = (unsafe { context.as_ref() }) else {
        return;
    };
    let body = context.body.load(Ordering::Relaxed) as *mut Body;
    let dir = context.dir.load(Ordering::Relaxed) as *const Vec2;
    let index = context.index.load(Ordering::Relaxed) as u32 as usize;
    let side = context.side.load(Ordering::Relaxed) as u32 as i32;
    let frame = context.entry_stack.load(Ordering::Relaxed);

    let Some(pellets) = pellets_for(index) else {
        return;
    };

    if pellets <= 1 || EXTRAS.swap(true, Ordering::Relaxed) {
        return;
    }
    let _extra = ExtraPellets;

    let arguments = read_stack_arguments(frame);
    let function = FIRE_SHELL.load(Ordering::Relaxed);
    if function == 0 {
        return;
    }
    // SAFETY: the entry address was resolved from this module at installation; the arguments are the caller's own values.
    let function: FireShell = unsafe { std::mem::transmute::<usize, FireShell>(function) };
    let _mute = SoundMute::engage();

    for _ in 1..pellets {
        // SAFETY: same call shape as the one this hook interrupts.
        unsafe { call_fire_shell(function, body, dir, index as i32, side, arguments) };
    }
}

/// Repeats the `FireShell` call with the caller's arguments.
#[cfg(not(feature = "1_151"))]
unsafe fn call_fire_shell(
    function: FireShell,
    body: *mut Body,
    dir: *const Vec2,
    index: i32,
    side: i32,
    arguments: (u8, u64, f32, i32),
) {
    // SAFETY: the caller passes the entry point and arguments it just read.
    unsafe {
        function(
            body,
            dir,
            index,
            side,
            arguments.0,
            arguments.1,
            arguments.2,
            arguments.3,
        )
    };
}

#[cfg(feature = "1_151")]
unsafe fn call_fire_shell(
    function: FireShell,
    body: *mut Body,
    dir: *const Vec2,
    index: i32,
    side: i32,
    arguments: (u8, u64, f32),
) {
    // SAFETY: the caller passes the entry point and arguments it just read.
    unsafe {
        function(
            body,
            dir,
            index,
            side,
            arguments.0,
            arguments.1,
            arguments.2,
        )
    };
}

/// Reads `FireShell`'s stack arguments out of its frame.
#[cfg(not(feature = "1_151"))]
fn read_stack_arguments(frame: usize) -> (u8, u64, f32, i32) {
    let (recoil, unused, alignment, suppress) = STACK_ARGUMENTS;
    unsafe {
        (
            ((frame + recoil) as *const u8).read_unaligned(),
            ((frame + unused) as *const u64).read_unaligned(),
            ((frame + alignment) as *const f32).read_unaligned(),
            ((frame + suppress) as *const i32).read_unaligned(),
        )
    }
}

#[cfg(feature = "1_151")]
fn read_stack_arguments(frame: usize) -> (u8, u64, f32) {
    let (recoil, unused, power) = STACK_ARGUMENTS;
    unsafe {
        (
            ((frame + recoil) as *const u8).read_unaligned(),
            ((frame + unused) as *const u64).read_unaligned(),
            ((frame + power) as *const f32).read_unaligned(),
        )
    }
}

/// Clears [`EXTRAS`] on every exit path, including an unwind.
struct ExtraPellets;

impl Drop for ExtraPellets {
    fn drop(&mut self) {
        EXTRAS.store(false, Ordering::Relaxed);
    }
}

/// Silences sounds while the extra pellets are spawned.
struct SoundMute {
    address: usize,
    previous: u8,
}

impl SoundMute {
    /// A disabled mute when the switch could not be resolved.
    fn engage() -> Self {
        let address = SOUND_SWITCH.load(Ordering::Relaxed);
        if address == 0 {
            return Self {
                address: 0,
                previous: 0,
            };
        }

        // SAFETY: installation resolved the address of a writable data byte.
        let previous = unsafe { *(address as *const u8) };
        unsafe { *(address as *mut u8) = 0 };

        Self { address, previous }
    }
}

impl Drop for SoundMute {
    fn drop(&mut self) {
        if self.address != 0 {
            // SAFETY: the byte was read and cleared by `engage`.
            unsafe { *(self.address as *mut u8) = self.previous };
        }
    }
}

/// Prepares the hooks the configuration needs.
///
/// # Safety
///
/// Must run before any gun fires.
pub unsafe fn patch(
    session: &mut PatchSession,
    module: ProcessModule,
    enabled: Enabled,
) -> patchy::Result<()> {
    if !enabled.any() {
        return Ok(());
    }

    SOUND_SWITCH.store(module.resolve_rva(SOUND_SWITCH_RVA)?, Ordering::Relaxed);

    if enabled.pellets {
        let address = module.resolve_rva(ENTRY_RVA)?;
        FIRE_SHELL.store(address, Ordering::Relaxed);
        // SAFETY: the trampoline replays the replaced prologue and returns to
        // the first instruction it did not take.
        unsafe {
            session.detour_trampoline(address, ENTRY_STOLEN.len(), entry_trampoline(address))?
        };
        log::debug!("Prepared shotgun entry hook at {address:#x}");
    }

    if enabled.spread {
        let address = module.resolve_rva(SPREAD_RVA)?;
        // SAFETY: the trampoline replays the replaced load.
        unsafe {
            session.detour_trampoline(address, SPREAD_ORIGINAL.len(), spread_trampoline(address))?
        };
        log::debug!("Prepared spread hook at {address:#x}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;

    /// Tests that touch the global pattern run one at a time.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> MutexGuard<'static, ()> {
        TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn ammo() -> Ammo {
        unsafe { std::mem::zeroed() }
    }

    #[test]
    fn pellets_zero_and_one_mean_a_single_shell() {
        let _guard = lock();
        let ammos = [ammo(), ammo(), ammo(), ammo()];
        let settings = [
            Settings {
                pellets: Some(0),
                spread: None,
            },
            Settings {
                pellets: Some(1),
                spread: None,
            },
            Settings {
                pellets: Some(8),
                spread: None,
            },
            Settings::default(),
        ];
        let enabled = configure(&ammos, &settings);
        assert!(enabled.pellets);
        assert!(!enabled.spread);
        assert_eq!(pellets_for(0), Some(1));
        assert_eq!(pellets_for(1), Some(1));
        assert_eq!(pellets_for(2), Some(8));
        assert_eq!(pellets_for(3), Some(1));
        assert_eq!(pellets_for(4), None);
    }

    #[test]
    fn spread_is_resolved_by_ammo_pointer_and_rejects_non_finite_values() {
        let _guard = lock();
        let ammos = [ammo(), ammo(), ammo()];
        let settings = [
            Settings {
                pellets: None,
                spread: Some(0.25),
            },
            Settings {
                pellets: None,
                spread: Some(f32::INFINITY),
            },
            Settings::default(),
        ];
        let enabled = configure(&ammos, &settings);
        assert!(!enabled.pellets);
        assert!(enabled.spread);

        let base = ammos.as_ptr() as usize;
        let stride = std::mem::size_of::<Ammo>();
        assert_eq!(spread_for(base), Some(0.25));
        assert_eq!(spread_for(base + stride), None);
        assert_eq!(spread_for(base + 2 * stride), None);
        // Off-list pointers, misaligned pointers and overflow are all vanilla.
        assert_eq!(spread_for(base.wrapping_sub(stride)), None);
        assert_eq!(spread_for(base + 1), None);
        assert_eq!(spread_for(usize::MAX), None);
    }

    #[test]
    fn no_configured_values_need_no_hook_group() {
        let _guard = lock();
        let ammos = [ammo(), ammo()];
        let settings = [
            Settings {
                pellets: Some(1),
                spread: None,
            },
            Settings::default(),
        ];
        assert!(!configure(&ammos, &settings).any());
    }

    #[test]
    fn context_prefix_captures_the_entry_stack_without_touching_the_prologue() {
        let prefix = context_prefix();
        assert_eq!(&prefix[..2], &[0x49, 0xba]);
        assert_eq!(
            usize::from_le_bytes(prefix[2..10].try_into().unwrap()),
            std::ptr::addr_of!(CONTEXT) as usize
        );
        assert_eq!(&prefix[10..], &[0x49, 0x89, 0x62, 0x20]); // MOV [R10+0x20],RSP
    }

    #[test]
    fn context_setup_stores_the_four_register_arguments() {
        let setup = context_stores();
        assert_eq!(&setup[..2], &[0x48, 0xb8]);
        assert_eq!(
            usize::from_le_bytes(setup[2..10].try_into().unwrap()),
            std::ptr::addr_of!(CONTEXT) as usize
        );
        for expected in [
            &[0x48u8, 0x89, 0x08][..],
            &[0x48, 0x89, 0x50, 0x08][..],
            &[0x4c, 0x89, 0x40, 0x10][..],
            &[0x4c, 0x89, 0x48, 0x18][..],
            &[0x48, 0x89, 0xc1][..],
        ] {
            assert!(setup
                .windows(expected.len())
                .any(|window| window == expected));
        }
    }

    #[test]
    fn entry_trampoline_replays_the_prologue_and_returns_to_the_body() {
        let address = 0x1400300d0;
        let code = entry_trampoline(address).build(address + 0x10000).unwrap();
        assert!(code.starts_with(ENTRY_STOLEN));
        assert_eq!(
            &code[ENTRY_STOLEN.len()..ENTRY_STOLEN.len() + 10],
            &context_prefix()[..10]
        );
        assert!(code.windows(4).any(|window| window == SUB_RSP_8));
        assert!(code.windows(4).any(|window| window == ADD_RSP_8));
        assert_eq!(code[code.len() - 5], 0xe9);
        let displacement = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap());
        assert_eq!(
            (address + 0x10000 + code.len()) as i64 + displacement as i64,
            (address + ENTRY_STOLEN.len()) as i64
        );
    }

    #[test]
    fn spread_trampoline_replays_the_load_and_only_overrides_on_a_configured_ammo() {
        let address = 0x140052c20;
        let code = spread_trampoline(address).build(address + 0x10000).unwrap();
        assert!(code.starts_with(SPREAD_ORIGINAL));
        assert!(code.windows(3).any(|window| window == MOV_RCX_RDI));
        assert!(code.windows(4).any(|window| window == CMP_RAX_MINUS_ONE));
        assert!(code.windows(4).any(|window| window == MOVD_XMM2_EAX));
        // `JE rel32` to the replay path, then the final jump back.
        assert!(code.windows(2).any(|window| window == [0x0f, 0x84]));
        assert_eq!(code[code.len() - 5], 0xe9);
    }
}
