//! Per-ammo hit points and mass for plain cannon and harpoon shells.
//!
//! Every plain `FireShell` case creates its body with `CreateShell_` (`0x14004edd0` on 1.163, `0x14004c940` on 1.151) and then initializes it with `Body_InitializeCannonShell` (`0x140052a80` / `0x140050300`).
//! `Body_InitializeCannonShell` stores its 11th argument into both `Body::health` and `Body::health_max`; every vanilla case passes `1.0`.
//! The mod replaces that outgoing stack slot just before the call, using the live `Ammo*` in `RDX`.
//!
//! A plain shell's mass comes from the density argument passed to `CreateShell_`: the body is a regular triangle of circumradius `size / 2`, so Box2D gives it `mass = K * density * size^3` with `K = 1.5 * (3 * sqrt(3) / 4) / 8 = 0.24356964`.
//! The mod replaces the density stack argument of the seven plain-shell `CreateShell_` call sites so the resulting mass is the configured one.
//! `FireShell` keeps the selected `Ammo*` in `R15` at every one of those sites, and the helper only trusts it after matching the caller's return address against the plain-shell sites.
//!
//! Sites (stolen prologues are replayed before the callback):
//!
//! ```text
//! Steam 1.163                                  Steam 1.151
//! 140052a80 BulletImpact entry, 8 B            140050300 BulletImpact entry, 8 B
//! 14004edd0 CreateShell_ entry, 9 B            14004c940 CreateShell_ entry, 9 B
//! ```
//!
//! Both hooks are only installed when at least one ammo opts in.
//! Rockets, canisters and effect bodies are untouched.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use highfleet::general::CVec;
use patchy::{
    CallBridge, DetourSite, FlagPolicy, KeepReturn, PatchSession, ProcessModule, StackAlignment,
    Trampoline,
};

use crate::Ammo;

/// `Body_InitializeCannonShell` entry.
#[cfg(feature = "1_151")]
const BULLET_IMPACT_RVA: usize = 0x50300;
#[cfg(not(feature = "1_151"))]
const BULLET_IMPACT_RVA: usize = 0x52a80;

/// `CreateShell_` entry.
#[cfg(feature = "1_151")]
const CREATE_SHELL_RVA: usize = 0x4c940;
#[cfg(not(feature = "1_151"))]
const CREATE_SHELL_RVA: usize = 0x4edd0;

/// `MOV RAX,RSP` / `MOV [RAX+0x10],RBX`: the first two instructions of `Body_InitializeCannonShell` in both versions.
const BULLET_PROLOGUE: &[u8] = &[0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x10];

/// `PUSH RBX` / `SUB RSP,0xC0`: the first two instructions of `CreateShell_` in both versions.
const CREATE_SHELL_PROLOGUE: &[u8] = &[0x40, 0x53, 0x48, 0x81, 0xec, 0xc0, 0x00, 0x00, 0x00];

/// 11th argument (health) of `Body_InitializeCannonShell`, relative to its entry `RSP` (the caller's outgoing argument slot).
const BULLET_HEALTH_SLOT: usize = 0x58;
/// 5th argument (shape size `A`) of `CreateShell_`, relative to its entry `RSP`.
const CREATE_SIZE_SLOT: usize = 0x28;
/// 6th argument (density) of `CreateShell_`, relative to its entry `RSP`.
const CREATE_DENSITY_SLOT: usize = 0x30;

/// Mass of a regular triangle per unit density and cubed size: `1.5 * r * (3 * sqrt(3) / 4) * r^2` with `r = size / 2`.
const TRIANGLE_MASS_FACTOR: f64 = 1.5 * (3.0 * 1.732_050_807_568_877_2 / 4.0) / 8.0;

/// Return addresses of the seven plain-shell `CreateShell_` calls inside `FireShell` (behavior 5, 10, 15, 20, 25, 30 and 90 on 1.163; 5, 10, 15, 20, 25, 30 and 40 on 1.151).
#[cfg(feature = "1_151")]
const CREATE_SHELL_RETURNS: &[usize] = &[
    0x30ad2, 0x30c2a, 0x30d59, 0x30e83, 0x30faa, 0x310d5, 0x311fc,
];
#[cfg(not(feature = "1_151"))]
const CREATE_SHELL_RETURNS: &[usize] = &[
    0x3037d, 0x30505, 0x30655, 0x30793, 0x308b2, 0x309cc, 0x30b18,
];

/// `MOV RCX,RDX` (the `Ammo*` is the 2nd argument of `BulletImpact__`).
const MOV_RCX_RDX: [u8; 3] = [0x48, 0x89, 0xd1];
/// `MOV RCX,R15` (the selected `Ammo*` is in `R15` across `FireShell`).
const MOV_RCX_R15: [u8; 3] = [0x4c, 0x89, 0xf9];

/// Entry `RSP` captured by the `Body_InitializeCannonShell` trampoline.
static BULLET_ENTRY_STACK: AtomicUsize = AtomicUsize::new(0);
/// Entry `RSP` captured by the `CreateShell_` trampoline.
static CREATE_ENTRY_STACK: AtomicUsize = AtomicUsize::new(0);
/// Runtime base of the game module, for return-address RVA matching.
static MODULE_BASE: AtomicUsize = AtomicUsize::new(0);
/// The game's ammo table header, read at spawn time so table regrowth is safe.
static TABLE: OnceLock<usize> = OnceLock::new();

/// Optional per-ammo shell overrides. `None` keeps the vanilla value.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Settings {
    /// Shell body hit points, written into both `health` and `health_max`.
    pub health: Option<f32>,
    /// Shell body mass in game units.
    pub mass: Option<f32>,
}

/// Which hooks the configured ammo needs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Enabled {
    pub health: bool,
    pub mass: bool,
}

impl Enabled {
    pub fn any(self) -> bool {
        self.health || self.mass
    }
}

#[derive(Default)]
struct State {
    /// Settings by record position in the ammo table, which survives the table moving.
    ammo: HashMap<usize, Settings>,
}

impl State {
    fn new(ammos: &[Ammo], settings: &[Settings]) -> (Self, Enabled) {
        assert_eq!(ammos.len(), settings.len());
        let mut state = State::default();
        let mut enabled = Enabled::default();

        for (index, (ammo, settings)) in ammos.iter().zip(settings).enumerate() {
            if settings.health.is_none() && settings.mass.is_none() {
                continue;
            }
            let behavior = ammo.padding_cch;
            if !supported_behavior(behavior) {
                log::warn!(
                    "Ammo entry {index} ({}): health/mass ignored because behavior {behavior} \
                     is not a plain cannon or harpoon shell",
                    ammo.item_name.get_string()
                );
                continue;
            }

            let health = match settings.health {
                Some(value) if value.is_finite() => Some(value),
                Some(_) => {
                    log::warn!(
                        "Ammo entry {index} ({}): health is not finite; keeping vanilla 1.0",
                        ammo.item_name.get_string()
                    );
                    None
                }
                None => None,
            };
            let mass = match settings.mass {
                Some(value) if value.is_finite() && value > 0.0 => Some(value),
                Some(_) => {
                    log::warn!(
                        "Ammo entry {index} ({}): mass must be positive and finite; keeping vanilla",
                        ammo.item_name.get_string()
                    );
                    None
                }
                None => None,
            };
            if health.is_none() && mass.is_none() {
                continue;
            }

            enabled.health |= health.is_some();
            enabled.mass |= mass.is_some();
            log::info!(
                "Ammo entry {index} ({}): shell health {}, mass {}",
                ammo.item_name.get_string(),
                health.map_or("1.0 (vanilla)".to_owned(), |value| value.to_string()),
                mass.map_or("vanilla".to_owned(), |value| value.to_string()),
            );
            state.ammo.insert(index, Settings { health, mass });
        }

        (state, enabled)
    }

    fn settings(&self, table: &CVec<Ammo>, ammo: *const Ammo) -> Option<Settings> {
        let index = table.index_of(ammo)?;
        self.ammo.get(&index).copied()
    }
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn with_state<T>(f: impl FnOnce(&State) -> T) -> Option<T> {
    STATE.get().map(|state| {
        let guard = state.lock().unwrap_or_else(|poison| poison.into_inner());
        f(&guard)
    })
}

fn settings_for(ammo: *const Ammo) -> Option<Settings> {
    let &table = TABLE.get()?;
    // SAFETY: `table` is the game's ammo table header, which outlives the hooks.
    let table = unsafe { &*(table as *const CVec<Ammo>) };
    with_state(|state| state.settings(table, ammo)).flatten()
}

/// Returns whether `behavior` selects one of the plain-shell `FireShell` cases.
fn supported_behavior(behavior: u32) -> bool {
    match behavior {
        5 | 10 | 15 | 20 | 25 | 30 | 40 => true,
        // 1.163 has the harpoon case 90; 1.151 does not.
        #[cfg(not(feature = "1_151"))]
        90 => true,
        _ => false,
    }
}

/// Resolves the ammo that opt in and returns the hook groups to install.
///
/// `health` and `mass` are independent.
/// Health is any finite value; mass must be finite and positive because the engine turns it into the Box2D fixture density.
pub fn configure(ammos: &[Ammo], settings: &[Settings]) -> Enabled {
    let (state, enabled) = State::new(ammos, settings);
    *STATE
        .get_or_init(|| Mutex::new(State::default()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner()) = state;
    enabled
}

/// Box2D density that gives a triangle shell of half-extent `size` the requested game-unit mass.
fn density_for_mass(mass: f32, size: f32) -> f32 {
    let size = size as f64;
    ((mass as f64) / (TRIANGLE_MASS_FACTOR * size * size * size)) as f32
}

/// Replaces the outgoing health argument before `Body_InitializeCannonShell` copies it into the new body.
unsafe extern "C" fn apply_health(ammo: *const Ammo) {
    let stack = BULLET_ENTRY_STACK.load(Ordering::Relaxed);
    if stack == 0 {
        return;
    }
    let Some(settings) = settings_for(ammo) else {
        return;
    };
    let Some(health) = settings.health else {
        return;
    };
    // SAFETY: the trampoline captured the caller's outgoing stack slot before
    // entering `Body_InitializeCannonShell`.
    unsafe {
        ((stack + BULLET_HEALTH_SLOT) as *mut f32).write_unaligned(health);
    }
}

/// Replaces the outgoing density argument before `CreateShell_` builds the shell body and derives its mass.
unsafe extern "C" fn apply_mass(ammo: *const Ammo) {
    let stack = CREATE_ENTRY_STACK.load(Ordering::Relaxed);
    if stack == 0 {
        return;
    }
    // SAFETY: `stack` is the entry `RSP` of `CreateShell_`, whose first word is
    // the return address.
    let return_address = unsafe { (stack as *const usize).read_unaligned() };
    let base = MODULE_BASE.load(Ordering::Relaxed);
    let Some(return_rva) = return_address.checked_sub(base) else {
        return;
    };
    if !CREATE_SHELL_RETURNS.contains(&return_rva) {
        return;
    }
    let Some(settings) = settings_for(ammo) else {
        return;
    };
    let Some(mass) = settings.mass else {
        return;
    };
    // SAFETY: the matching return addresses belong to `FireShell`'s plain
    // shell cases, whose 5th and 6th stack arguments are the shape size and
    // density.
    let size = unsafe { ((stack + CREATE_SIZE_SLOT) as *const f32).read_unaligned() };
    if !size.is_finite() || size <= 0.0 {
        return;
    }
    let density = density_for_mass(mass, size);
    if !density.is_finite() || density <= 0.0 {
        return;
    }
    // SAFETY: same caller frame as the size read above.
    unsafe {
        ((stack + CREATE_DENSITY_SLOT) as *mut f32).write_unaligned(density);
    }
}

/// `MOV R10,<slot>; MOV [R10],RSP`.
fn capture_stack_pointer(slot: usize) -> Vec<u8> {
    let mut code = Vec::with_capacity(13);
    code.extend_from_slice(&[0x49, 0xba]);
    code.extend_from_slice(&(slot as u64).to_le_bytes());
    code.extend_from_slice(&[0x49, 0x89, 0x22]);
    code
}

fn health_trampoline(site: &DetourSite) -> Trampoline {
    let mut code = Trampoline::new();
    code.bytes(&capture_stack_pointer(
        std::ptr::addr_of!(BULLET_ENTRY_STACK) as usize,
    ));
    // SAFETY: the site holds the two complete, relocation-free entry instructions.
    unsafe { site.replay_verbatim(&mut code) };
    // SAFETY: the callback takes only register arguments and the replayed
    // instructions leave RSP at its entry alignment.
    unsafe {
        code.call(CallBridge {
            callback: apply_health as *const (),
            incoming_stack: StackAlignment::Offset8,
            flags: FlagPolicy::Preserve,
            keep_return: KeepReturn::Neither,
            before_call: &MOV_RCX_RDX,
            after_call: &[],
        });
    }
    site.resume(&mut code);
    code
}

fn mass_trampoline(site: &DetourSite) -> Trampoline {
    let mut code = Trampoline::new();
    code.bytes(&capture_stack_pointer(
        std::ptr::addr_of!(CREATE_ENTRY_STACK) as usize,
    ));
    // SAFETY: the site holds `PUSH RBX` and `SUB RSP,0xC0`, both relocation-free.
    unsafe { site.replay_verbatim(&mut code) };
    // SAFETY: `PUSH RBX` and `SUB RSP,0xC0` leave RSP 16-byte aligned, and the
    // callback takes only register arguments.
    unsafe {
        code.call(CallBridge {
            callback: apply_mass as *const (),
            incoming_stack: StackAlignment::Aligned16,
            flags: FlagPolicy::Preserve,
            keep_return: KeepReturn::Neither,
            before_call: &MOV_RCX_R15,
            after_call: &[],
        });
    }
    site.resume(&mut code);
    code
}

/// Prepares the hooks the configuration needs.
///
/// # Safety
///
/// Must run before any gun fires.
/// `table` must be the game's ammo table header, which outlives the hooks.
pub unsafe fn patch(
    session: &mut PatchSession,
    module: ProcessModule,
    table: *const CVec<Ammo>,
    enabled: Enabled,
) -> patchy::Result<()> {
    if !enabled.any() {
        return Ok(());
    }
    // A second call keeps the first header; the game has only one ammo table.
    let _ = TABLE.set(table as usize);
    MODULE_BASE.store(module.base_address(), Ordering::Relaxed);

    if enabled.health {
        let address = module.resolve_rva(BULLET_IMPACT_RVA)?;
        // SAFETY: the trampoline replays the captured entry prologue and resumes
        // after it.
        unsafe {
            session.detour_trampoline(address, BULLET_PROLOGUE.len(), |site| {
                Ok(health_trampoline(&site))
            })?;
        }
        log::debug!("Prepared shell health hook at {address:#x}");
    }

    if enabled.mass {
        let address = module.resolve_rva(CREATE_SHELL_RVA)?;
        // SAFETY: the trampoline replays the captured entry prologue and resumes
        // after it.
        unsafe {
            session.detour_trampoline(address, CREATE_SHELL_PROLOGUE.len(), |site| {
                Ok(mass_trampoline(&site))
            })?;
        }
        log::debug!("Prepared shell mass hook at {address:#x}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> crate::config::Config {
        #[cfg(feature = "1_151")]
        let json = include_str!("../ammo_extended_1_151.json");
        #[cfg(not(feature = "1_151"))]
        let json = include_str!("../ammo_extended_1_163.json");
        crate::config::parse(json).unwrap()
    }

    fn table_of(ammos: Vec<Ammo>) -> CVec<Ammo> {
        let mut table = CVec::empty();
        for ammo in ammos {
            table.insert(ammo);
        }
        table
    }

    fn record(table: &CVec<Ammo>, index: usize) -> *const Ammo {
        &table.as_slice()[index] as *const Ammo
    }

    #[test]
    fn density_for_mass_matches_the_vanilla_triangle_shell() {
        assert!((density_for_mass(0.951_44, 1.25) - 2.0).abs() < 1e-3);
        assert!((density_for_mass(3.567_94, 1.25) - 7.5).abs() < 1e-3);
        assert!((density_for_mass(1.0, 0.25) - 262.77).abs() < 0.1);
        for (mass, size) in [
            (15.925, 0.25f32),
            (31.65, 0.25),
            (85.64, 0.375),
            (114.17, 0.625),
        ] {
            let density = density_for_mass(mass, size);
            let round_trip = TRIANGLE_MASS_FACTOR * density as f64 * (size as f64).powi(3);
            assert!((round_trip - mass as f64).abs() < 0.01);
        }
    }

    #[test]
    fn supported_behaviors_match_the_plain_shell_cases() {
        for behavior in [5, 10, 15, 20, 25, 30, 40] {
            assert!(supported_behavior(behavior));
        }
        assert!(!supported_behavior(0));
        assert!(!supported_behavior(51));
        assert!(!supported_behavior(54));
        assert!(!supported_behavior(60));
        assert!(!supported_behavior(100));
        #[cfg(feature = "1_151")]
        assert!(!supported_behavior(90));
        #[cfg(not(feature = "1_151"))]
        assert!(supported_behavior(90));
    }

    #[test]
    fn health_and_mass_are_independent_and_ignore_unsupported_ammo() {
        let mut config = test_config();
        config.ammos[1].padding_cch = 15;
        config.ammos[2].padding_cch = 20;
        config.ammos[3].padding_cch = 52;
        config.ammos[4].padding_cch = 15;
        config.ammos[1].logic = 100;
        config.ammos[2].logic = 100;
        config.ammos[3].logic = 130;
        config.ammos[4].logic = 100;
        let mut settings = vec![Settings::default(); config.ammos.len()];
        settings[1] = Settings {
            health: Some(5.0),
            mass: None,
        };
        settings[2] = Settings {
            health: None,
            mass: Some(60.0),
        };
        settings[4] = Settings {
            health: Some(2.0),
            mass: Some(10.0),
        };
        settings[3] = Settings {
            health: Some(3.0),
            mass: Some(3.0),
        };
        settings[5] = Settings {
            health: Some(f32::INFINITY),
            mass: Some(0.0),
        };
        let table = table_of(config.ammos);
        let (state, enabled) = State::new(table.as_slice(), &settings);
        assert_eq!(
            enabled,
            Enabled {
                health: true,
                mass: true
            }
        );
        assert_eq!(
            state.settings(&table, record(&table, 1)),
            Some(Settings {
                health: Some(5.0),
                mass: None
            })
        );
        assert_eq!(
            state.settings(&table, record(&table, 2)),
            Some(Settings {
                health: None,
                mass: Some(60.0)
            })
        );
        assert_eq!(
            state.settings(&table, record(&table, 4)),
            Some(Settings {
                health: Some(2.0),
                mass: Some(10.0)
            })
        );
        // Rocket behavior 52 is not a plain shell case.
        assert_eq!(state.settings(&table, record(&table, 3)), None);
        // Both values invalid, so the entry is not registered.
        assert_eq!(state.settings(&table, record(&table, 5)), None);
        assert_eq!(state.settings(&table, record(&table, 0)), None);
    }

    #[test]
    fn settings_follow_their_record_when_the_table_regrows() {
        let mut config = test_config();
        config.ammos[1].padding_cch = 15;
        let mut settings = vec![Settings::default(); config.ammos.len()];
        settings[1] = Settings {
            health: Some(4.0),
            mass: Some(60.0),
        };
        let mut table = table_of(config.ammos);
        let (state, _) = State::new(table.as_slice(), &settings);
        let pointer = record(&table, 1);
        assert_eq!(
            state.settings(&table, pointer),
            Some(Settings {
                health: Some(4.0),
                mass: Some(60.0)
            })
        );
        // Growing past capacity moves every record to a new block.
        table.reserve(table.capacity() + 1);
        assert_ne!(record(&table, 1), pointer);
        assert_eq!(
            state.settings(&table, record(&table, 1)),
            Some(Settings {
                health: Some(4.0),
                mass: Some(60.0)
            })
        );
    }

    #[test]
    fn return_address_tables_have_seven_distinct_plain_shell_sites() {
        assert_eq!(CREATE_SHELL_RETURNS.len(), 7);
        for (index, address) in CREATE_SHELL_RETURNS.iter().enumerate() {
            assert!(!CREATE_SHELL_RETURNS[..index].contains(address));
        }
    }

    #[test]
    fn capture_stack_pointer_embeds_the_slot_address() {
        let slot = std::ptr::addr_of!(BULLET_ENTRY_STACK) as usize;
        let bytes = capture_stack_pointer(slot);
        assert_eq!(&bytes[..2], &[0x49, 0xba]);
        assert_eq!(usize::from_le_bytes(bytes[2..10].try_into().unwrap()), slot);
        assert_eq!(&bytes[10..], &[0x49, 0x89, 0x22]);
    }

    fn trampoline_bytes(trampoline: Trampoline, address: usize, snapshot: &[u8]) -> Vec<u8> {
        let plan = trampoline.into_plan().unwrap();
        let len = snapshot.len();
        plan.build_for_site(address + 0x10000, snapshot, address + len)
            .unwrap()
    }

    #[test]
    fn health_trampoline_captures_stack_replays_prologue_and_resumes() {
        let address = 0x1_4000_0000usize + BULLET_IMPACT_RVA;
        let site = DetourSite::new(BULLET_PROLOGUE.len());
        let code = trampoline_bytes(health_trampoline(&site), address, BULLET_PROLOGUE);
        let prefix = capture_stack_pointer(std::ptr::addr_of!(BULLET_ENTRY_STACK) as usize);
        assert!(code.starts_with(&prefix));
        let prologue_at = prefix.len();
        assert_eq!(
            &code[prologue_at..prologue_at + BULLET_PROLOGUE.len()],
            BULLET_PROLOGUE
        );
        assert_eq!(code[code.len() - 5], 0xe9);
        let displacement = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap());
        assert_eq!(
            (address + 0x10000 + code.len()) as i64 + displacement as i64,
            (address + BULLET_PROLOGUE.len()) as i64
        );
    }

    #[test]
    fn mass_trampoline_captures_stack_replays_prologue_and_resumes() {
        let address = 0x1_4000_0000usize + CREATE_SHELL_RVA;
        let site = DetourSite::new(CREATE_SHELL_PROLOGUE.len());
        let code = trampoline_bytes(mass_trampoline(&site), address, CREATE_SHELL_PROLOGUE);
        let prefix = capture_stack_pointer(std::ptr::addr_of!(CREATE_ENTRY_STACK) as usize);
        assert!(code.starts_with(&prefix));
        let prologue_at = prefix.len();
        assert_eq!(
            &code[prologue_at..prologue_at + CREATE_SHELL_PROLOGUE.len()],
            CREATE_SHELL_PROLOGUE
        );
        assert_eq!(code[code.len() - 5], 0xe9);
        let displacement = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap());
        assert_eq!(
            (address + 0x10000 + code.len()) as i64 + displacement as i64,
            (address + CREATE_SHELL_PROLOGUE.len()) as i64
        );
    }
}
