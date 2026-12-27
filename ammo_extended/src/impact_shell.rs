//! Zero-explosive plain shells become impact shells.
//!
//! A plain cannon shell (logic `100`) with `explosive_power == 0` has no vanilla contact detonation: `Projectile_DetonateOnImpulse` only explodes bodies with a nonzero explosive power.
//! The vanilla shell stays alive and slides or rests on the target until its TTL expires.
//! This module turns such a shell into an impact shell:
//!
//! * A direct hit removes the shell through the same `Body_Kill` path the TTL expiry uses, with no blast or death effects.
//! * A glancing hit reflects the shell's velocity about the contact normal at full speed and points the shell along the new velocity, so it ricochets and keeps flying.
//!
//! Every contact record handled by `Physics_ProcessContactRecord` is checked, so an impact shell reacts to everything a plain shell collides with.
//! The contact normal splits direct hits (within 45 degrees of the normal) from glancing hits (more than 45 degrees off the normal).
//!
//! The incoming velocity is the previous step's synced velocity that `SomethingPhysicTask` saves at `Body+0x150/+0x154` before `b2World_Step`.
//!
//! Sites:
//!
//! ```text
//! Steam 1.163                                  Steam 1.151
//! 1402849a0 Physics_ProcessContactRecord       1402623c0 Physics_ProcessContactRecord
//! 140049ea0 Body_Kill                          140047aa0 Body_Kill
//! 140051e20 Body_SetLinearVelocity             14004f900 Body_SetLinearVelocity
//! 140051850 Body_SetAngle                      14004f3c0 Body_SetAngle
//! ```

use std::sync::OnceLock;

use highfleet::general::Link;
use patchy::{
    CallBridge, DetourSite, FlagPolicy, KeepReturn, PatchSession, ProcessModule, StackAlignment,
    Trampoline,
};

#[cfg(feature = "1_151")]
use highfleet::v1_151::Body;
#[cfg(not(feature = "1_151"))]
use highfleet::v1_163::Body;

/// Plain shell projectile logic id (`Body::logic`).
const PLAIN_SHELL_LOGIC: i32 = 100;

/// `Physics_ProcessContactRecord` entry, the per-contact handler called after `b2World_Step` for every solved contact record.
#[cfg(feature = "1_151")]
const CONTACT_RECORD_RVA: usize = 0x2623c0;
#[cfg(not(feature = "1_151"))]
const CONTACT_RECORD_RVA: usize = 0x2849a0;

/// `push rbp; push rbx; push r12; push r15`, the first four instructions of `Physics_ProcessContactRecord` in both versions.
const CONTACT_RECORD_PROLOGUE: &[u8] = &[0x40, 0x55, 0x53, 0x41, 0x54, 0x41, 0x57];

/// `Body_Kill` (`vtable +0x48`), also reached by `Body_PreStepUpdate` when a projectile's TTL expires.
#[cfg(feature = "1_151")]
const BODY_KILL_RVA: usize = 0x47aa0;
#[cfg(not(feature = "1_151"))]
const BODY_KILL_RVA: usize = 0x49ea0;

/// `Body_SetLinearVelocity`, which writes both `Body` and its Box2D body.
#[cfg(feature = "1_151")]
const SET_LINEAR_VELOCITY_RVA: usize = 0x4f900;
#[cfg(not(feature = "1_151"))]
const SET_LINEAR_VELOCITY_RVA: usize = 0x51e20;

/// `Body_SetAngle`, which keeps the cached rotation and Box2D transform in sync.
#[cfg(feature = "1_151")]
const SET_ANGLE_RVA: usize = 0x4f3c0;
#[cfg(not(feature = "1_151"))]
const SET_ANGLE_RVA: usize = 0x51850;

/// Offset from `Body::velocity_x` to the previous step's synced velocity.
/// `SomethingPhysicTask` copies position and velocity from `+0x128` to `+0x148` before `b2World_Step`, placing the previous velocity at `+0x150/+0x154`.
const PREVIOUS_VELOCITY_OFFSET: usize = std::mem::offset_of!(Body, velocity_x) + 0x20;

/// Maximum cosine of the incidence angle (measured from the surface normal) that counts as a direct hit.
/// Hits within 45 degrees of the normal end the shell; more glancing hits ricochet.
const DIRECT_HIT_COS: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// The first part of the 0x48-byte contact record built by `b2CListener_PostSolve`.
/// The record holds two `Link`s (bodies A and B), the world contact point, the normal from A to B, and the impulses.
#[repr(C)]
struct ContactRecord {
    body_a: Link,
    body_b: Link,
    _point: [f32; 2],
    normal_x: f32,
    normal_y: f32,
}

/// Game functions resolved during installation.
struct GameFunctions {
    kill: unsafe extern "C" fn(*mut Body) -> bool,
    set_velocity: unsafe extern "C" fn(*mut Body, f32, f32),
    set_angle: unsafe extern "C" fn(*mut Body, f32),
}

static FUNCTIONS: OnceLock<GameFunctions> = OnceLock::new();

/// What an impact shell does on one contact.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ImpactAction {
    /// Reflect the velocity about the contact normal and keep flying.
    Ricochet { velocity_x: f32, velocity_y: f32 },
    /// Remove the shell without exploding it.
    Vanish,
}

/// Whether these body fields identify a zero-explosive plain shell.
fn is_impact_values(logic: i32, explosive_power: f32, state: i32, health: f32) -> bool {
    logic == PLAIN_SHELL_LOGIC && explosive_power == 0.0 && state != 0 && health > 0.0
}

/// Whether `body` is a live zero-explosive plain shell.
fn is_impact_shell(body: &Body) -> bool {
    is_impact_values(
        body.logic,
        body.explosive_power,
        body.base.state,
        body.health,
    )
}

/// Outward normal at the contact point for a shell on side A or B of the contact record.
/// Box2D's world normal points from body A to body B, so body A's outward normal is negated.
fn outward_normal(normal_x: f32, normal_y: f32, shell_is_a: bool) -> Option<(f32, f32)> {
    if !normal_x.is_finite() || !normal_y.is_finite() {
        return None;
    }

    let (mut x, mut y) = if shell_is_a {
        (-normal_x, -normal_y)
    } else {
        (normal_x, normal_y)
    };

    let length = (x * x + y * y).sqrt();
    if !length.is_finite() || length <= 1.0e-6 {
        return None;
    }

    x /= length;
    y /= length;
    Some((x, y))
}

/// Resolves one contact of an impact shell from its incoming velocity and the unit outward contact normal.
fn impact_action(
    velocity_x: f32,
    velocity_y: f32,
    outward_x: f32,
    outward_y: f32,
) -> Option<ImpactAction> {
    if !velocity_x.is_finite() || !velocity_y.is_finite() {
        return None;
    }

    let normal_speed = velocity_x * outward_x + velocity_y * outward_y;
    if !normal_speed.is_finite() || normal_speed >= 0.0 {
        // Separating or sliding along the surface: not an incoming hit.
        return None;
    }

    let speed = (velocity_x * velocity_x + velocity_y * velocity_y).sqrt();
    if !speed.is_finite() || speed <= 0.0 {
        return None;
    }

    let cos_incidence = -normal_speed / speed;
    if cos_incidence >= DIRECT_HIT_COS {
        return Some(ImpactAction::Vanish);
    }

    let velocity_x = velocity_x - 2.0 * normal_speed * outward_x;
    let velocity_y = velocity_y - 2.0 * normal_speed * outward_y;
    if velocity_x.is_finite() && velocity_y.is_finite() {
        Some(ImpactAction::Ricochet {
            velocity_x,
            velocity_y,
        })
    } else {
        None
    }
}

/// Shell heading angle in the game's convention (`0` points up, `(0, -1)`).
fn direction_angle(velocity_x: f32, velocity_y: f32) -> f32 {
    velocity_x.atan2(-velocity_y)
}

/// Reads a field at `offset` bytes from the body's address.
unsafe fn read_field<T: Copy>(body: *const Body, offset: usize) -> T {
    // SAFETY: the caller proved the body pointer belongs to a live contact record and the field lies within Body.
    unsafe { (body.cast::<u8>().add(offset) as *const T).read_unaligned() }
}

/// Writes a field at `offset` bytes from the body's address.
unsafe fn write_field<T: Copy>(body: *mut Body, offset: usize, value: T) {
    // SAFETY: the caller proved the shell body is live and the field lies within Body.
    unsafe {
        (body.cast::<u8>().add(offset) as *mut T).write_unaligned(value);
    }
}

/// Reads the previous step's synced velocity from the shell body.
unsafe fn previous_velocity(body: *const Body) -> (f32, f32) {
    // SAFETY: the caller proved the body pointer belongs to a live contact record.
    unsafe {
        (
            read_field(body, PREVIOUS_VELOCITY_OFFSET),
            read_field(body, PREVIOUS_VELOCITY_OFFSET + 4),
        )
    }
}

/// Updates the previous-velocity scratch copy to the reflected velocity.
/// The game overwrites this copy before the next physics step.
/// Updating it makes any further contact record for the same shell in this step see the outgoing velocity.
unsafe fn set_previous_velocity(body: *mut Body, velocity_x: f32, velocity_y: f32) {
    // SAFETY: the caller proved the shell body is live.
    unsafe {
        write_field(body, PREVIOUS_VELOCITY_OFFSET, velocity_x);
        write_field(body, PREVIOUS_VELOCITY_OFFSET + 4, velocity_y);
    }
}

/// Resolves one side of a contact record.
unsafe fn handle_body(shell: *mut Body, normal_x: f32, normal_y: f32, shell_is_a: bool) {
    if shell.is_null() {
        return;
    }

    // SAFETY: the contact record holds live Body pointers.
    let body = unsafe { &*shell };
    if !is_impact_shell(body) {
        return;
    }

    let Some((outward_x, outward_y)) = outward_normal(normal_x, normal_y, shell_is_a) else {
        return;
    };

    // SAFETY: the shell is live and its previous velocity was synced before the step.
    let (velocity_x, velocity_y) = unsafe { previous_velocity(shell) };
    let Some(action) = impact_action(velocity_x, velocity_y, outward_x, outward_y) else {
        return;
    };

    let Some(functions) = FUNCTIONS.get() else {
        return;
    };

    match action {
        ImpactAction::Vanish => {
            log::debug!(
                "Impact shell {shell:p} vanished on a direct hit: v=({velocity_x}, {velocity_y}), n=({outward_x}, {outward_y})"
            );

            // SAFETY: same teardown as vanilla TTL expiry; no blast is spawned.
            let _ = unsafe { (functions.kill)(shell) };
        }
        ImpactAction::Ricochet {
            velocity_x: out_x,
            velocity_y: out_y,
        } => {
            let angle = direction_angle(out_x, out_y);
            log::debug!(
                "Impact shell {shell:p} ricocheted: ({velocity_x}, {velocity_y}) -> ({out_x}, {out_y}), angle {angle}"
            );

            // SAFETY: the body is live and both setters update Box2D as well.
            unsafe {
                (functions.set_velocity)(shell, out_x, out_y);
                if angle.is_finite() {
                    (functions.set_angle)(shell, angle);
                }
                set_previous_velocity(shell, out_x, out_y);
            }
        }
    }
}

/// `Physics_ProcessContactRecord` entry callback.
unsafe extern "C" fn on_contact_record(record: *const ContactRecord) {
    // SAFETY: the trampoline passes the game's live 0x48-byte contact record.
    let Some(record) = (unsafe { record.as_ref() }) else {
        return;
    };

    // `Link::target` points at the Node base at offset zero of a Body.
    let body_a = record.body_a.target.cast::<Body>();
    let body_b = record.body_b.target.cast::<Body>();
    if body_a.is_null() && body_b.is_null() {
        return;
    }

    // SAFETY: both sides are checked independently and each body is live.
    unsafe {
        handle_body(body_a, record.normal_x, record.normal_y, true);
        handle_body(body_b, record.normal_x, record.normal_y, false);
    }
}

fn contact_trampoline(site: &DetourSite) -> Trampoline {
    let mut code = Trampoline::new();

    // SAFETY: the site holds the four complete, relocation-free entry push instructions.
    unsafe {
        site.replay_verbatim(&mut code);
    }

    // The prologue pushes four registers, leaving RSP at entry alignment.
    // SAFETY: the callback takes the record in RCX and the replayed prologue leaves it there.
    unsafe {
        code.call(CallBridge {
            callback: on_contact_record as *const (),
            incoming_stack: StackAlignment::Offset8,
            flags: FlagPolicy::Preserve,
            keep_return: KeepReturn::Neither,
            before_call: &[],
            after_call: &[],
        });
    }

    site.resume(&mut code);
    code
}

/// Prepares the impact-shell contact hook.
///
/// # Safety
///
/// Must run before any shell is fired.
pub unsafe fn patch(session: &mut PatchSession, module: ProcessModule) -> patchy::Result<()> {
    let address = module.resolve_rva(CONTACT_RECORD_RVA)?;

    let functions = GameFunctions {
        // SAFETY: the RVAs resolve to the game functions named in the module docs.
        kill: unsafe { std::mem::transmute(module.resolve_rva(BODY_KILL_RVA)?) },
        set_velocity: unsafe { std::mem::transmute(module.resolve_rva(SET_LINEAR_VELOCITY_RVA)?) },
        set_angle: unsafe { std::mem::transmute(module.resolve_rva(SET_ANGLE_RVA)?) },
    };
    let _ = FUNCTIONS.set(functions);

    // SAFETY: the trampoline replays the captured entry prologue and resumes after it.
    unsafe {
        session.detour_trampoline(address, CONTACT_RECORD_PROLOGUE.len(), |site| {
            Ok(contact_trampoline(&site))
        })?;
    }
    log::debug!("Prepared impact shell contact hook at {address:#x}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn contact_record_layout_matches_the_game_record() {
        assert_eq!(size_of::<Link>(), 0x18);
        assert_eq!(offset_of!(Link, target), 8);
        assert_eq!(offset_of!(ContactRecord, body_a), 0);
        assert_eq!(offset_of!(ContactRecord, body_b), 0x18);
        assert_eq!(offset_of!(ContactRecord, normal_x), 0x38);
        assert_eq!(offset_of!(ContactRecord, normal_y), 0x3c);
    }

    #[test]
    fn only_live_zero_explosive_plain_shells_are_impact_shells() {
        assert!(is_impact_values(100, 0.0, 1, 1.0));
        assert!(is_impact_values(100, -0.0, 2, 0.5));
        assert!(!is_impact_values(100, 0.3, 1, 1.0));
        assert!(!is_impact_values(100, 0.0, 0, 1.0));
        assert!(!is_impact_values(100, 0.0, 1, 0.0));
        assert!(!is_impact_values(100, 0.0, 1, f32::NAN));
        assert!(!is_impact_values(160, 0.0, 1, 1.0));
        assert!(!is_impact_values(135, 0.0, 1, 1.0));
        assert!(!is_impact_values(100, f32::NAN, 1, 1.0));
    }

    #[test]
    fn outward_normal_flips_side_a_and_rejects_bad_normals() {
        assert_eq!(outward_normal(0.0, 1.0, true), Some((-0.0, -1.0)));
        assert_eq!(outward_normal(0.0, 1.0, false), Some((0.0, 1.0)));

        let (x, y) = outward_normal(3.0, 4.0, false).unwrap();
        assert!((x - 0.6).abs() < 1.0e-6);
        assert!((y - 0.8).abs() < 1.0e-6);
        assert_eq!(outward_normal(0.0, 0.0, false), None);
        assert_eq!(outward_normal(f32::NAN, 1.0, false), None);
    }

    #[test]
    fn direct_hits_vanish_and_glancing_hits_ricochet() {
        // Straight into the surface: incidence 0 degrees, direct.
        assert_eq!(
            impact_action(0.0, -100.0, 0.0, 1.0),
            Some(ImpactAction::Vanish)
        );

        // 30 degrees off the normal: still direct.
        assert_eq!(
            impact_action(30.0, -52.0, 0.0, 1.0),
            Some(ImpactAction::Vanish)
        );

        // 60 degrees off the normal: glancing, reflects to the mirror path.
        let action = impact_action(86.6, -50.0, 0.0, 1.0).unwrap();
        match action {
            ImpactAction::Ricochet {
                velocity_x,
                velocity_y,
            } => {
                assert!((velocity_x - 86.6).abs() < 1.0e-3);
                assert!((velocity_y - 50.0).abs() < 1.0e-3);
            }
            other => panic!("expected ricochet, got {other:?}"),
        }
    }

    #[test]
    fn separating_sliding_and_invalid_contacts_are_ignored() {
        assert_eq!(impact_action(0.0, 100.0, 0.0, 1.0), None);
        assert_eq!(impact_action(100.0, 0.0, 0.0, 1.0), None);
        assert_eq!(impact_action(0.0, 0.0, 0.0, 1.0), None);
        assert_eq!(impact_action(f32::NAN, -1.0, 0.0, 1.0), None);
        assert_eq!(impact_action(0.0, -1.0, f32::NAN, 1.0), None);
    }

    #[test]
    fn ricochet_preserves_speed() {
        let action = impact_action(100.0, -25.0, 0.0, 1.0).unwrap();
        match action {
            ImpactAction::Ricochet {
                velocity_x,
                velocity_y,
            } => {
                let in_speed = (100.0f32 * 100.0 + 25.0 * 25.0).sqrt();
                let out_speed = (velocity_x * velocity_x + velocity_y * velocity_y).sqrt();
                assert!((in_speed - out_speed).abs() < 1.0e-3);
                assert!(velocity_y > 0.0);
            }
            other => panic!("expected ricochet, got {other:?}"),
        }
    }

    #[test]
    fn direction_angle_points_up_at_zero() {
        assert!(direction_angle(0.0, -1.0).abs() < 1.0e-6);
        assert!((direction_angle(1.0, 0.0) - std::f32::consts::FRAC_PI_2).abs() < 1.0e-6);
        assert!((direction_angle(0.0, 1.0) - std::f32::consts::PI).abs() < 1.0e-6);
    }

    #[test]
    fn previous_velocity_offset_matches_the_saved_state_fields() {
        assert_eq!(offset_of!(Body, position_x), 0x128);
        assert_eq!(offset_of!(Body, velocity_x), 0x130);
        assert_eq!(offset_of!(Body, velocity_y), 0x134);
        assert_eq!(offset_of!(Body, base), 0);
        assert_eq!(offset_of!(highfleet::general::Node, state), 0x48);
        assert_eq!(PREVIOUS_VELOCITY_OFFSET, 0x150);
    }

    fn trampoline_bytes(trampoline: Trampoline, address: usize, snapshot: &[u8]) -> Vec<u8> {
        let plan = trampoline.into_plan().unwrap();
        let len = snapshot.len();
        plan.build_for_site(address + 0x10000, snapshot, address + len)
            .unwrap()
    }

    #[test]
    fn contact_trampoline_replays_the_prologue_and_resumes() {
        let address = 0x1_4000_0000usize + CONTACT_RECORD_RVA;
        let site = DetourSite::new(CONTACT_RECORD_PROLOGUE.len());
        let code = trampoline_bytes(contact_trampoline(&site), address, CONTACT_RECORD_PROLOGUE);
        assert!(code.starts_with(CONTACT_RECORD_PROLOGUE));
        assert_eq!(code[code.len() - 5], 0xe9);
        let displacement = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap());
        assert_eq!(
            (address + 0x10000 + code.len()) as i64 + displacement as i64,
            (address + CONTACT_RECORD_PROLOGUE.len()) as i64
        );
    }

    #[test]
    fn site_tables_match_the_two_versions() {
        #[cfg(feature = "1_151")]
        {
            assert_eq!(CONTACT_RECORD_RVA, 0x2623c0);
            assert_eq!(BODY_KILL_RVA, 0x47aa0);
            assert_eq!(SET_LINEAR_VELOCITY_RVA, 0x4f900);
            assert_eq!(SET_ANGLE_RVA, 0x4f3c0);
        }
        #[cfg(not(feature = "1_151"))]
        {
            assert_eq!(CONTACT_RECORD_RVA, 0x2849a0);
            assert_eq!(BODY_KILL_RVA, 0x49ea0);
            assert_eq!(SET_LINEAR_VELOCITY_RVA, 0x51e20);
            assert_eq!(SET_ANGLE_RVA, 0x51850);
        }
    }
}
