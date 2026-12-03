//! A Highfleet mod to facilitate modifying and adding new calibers to the game

#[cfg(feature = "1_151")]
use highfleet::v1_151::Ammo;

#[cfg(feature = "1_163")]
use highfleet::v1_163::Ammo;

#[cfg(not(any(feature = "1_151", feature = "1_163")))]
use highfleet::v1_163::Ammo;
use log::{debug, error, trace, warn};

mod config;
mod missile_ttl;
mod rocket_sound;
mod rocket_speed;
#[cfg(not(feature = "1_151"))]
mod shop;
mod shrapnel;

highfleet_mod_api::export_logger!();
patchy::export_patchy!();

use patchy::{PatchSession, ProcessModule};
use std::error::Error;
use std::ffi::{c_char, CStr};
use std::slice;

const TARGET_BUILD: &str = if cfg!(feature = "1_151") {
    "Steam 1.151"
} else {
    "Steam 1.163"
};

// Verified RVAs of the game's ammo record calls:
// [Ammo_DestroyRecord, VectorAmmo_GrowInsert, CopyAmmoWithClear].
// They are mapped for 1.163 only; a zero leaves the list to the previous behaviour.
#[cfg(not(feature = "1_151"))]
const AMMO_RECORD_CALLS: [usize; 3] = [0x1a5ad0, 0x19a380, 0x289080];
#[cfg(feature = "1_151")]
const AMMO_RECORD_CALLS: [usize; 3] = [0, 0, 0];

type DestroyRecord = unsafe extern "system" fn(*mut Ammo);
type InsertRecord = unsafe extern "system" fn(*mut *mut Ammo, *mut Ammo, *const Ammo) -> *mut Ammo;
type CopyRecord = unsafe extern "system" fn(*mut Ammo, *const Ammo) -> *mut Ammo;

unsafe fn prepare_patches(session: &mut PatchSession, module: ProcessModule) -> patchy::Result {
    // Equivalent to `MOV EAX, dword ptr [R15 + 0xCC]`.
    let switch_instruction: [u8; 7] = [0x41, 0x8b, 0x87, 0xcc, 0x00, 00, 00];

    let switch_rva = if cfg!(feature = "1_151") {
        0x30a37
    } else {
        0x302c8
    };
    session.overwrite(module.resolve_rva(switch_rva)?, &switch_instruction)?;
    missile_ttl::patch(session, module)?;
    rocket_speed::patch(session, module)?;
    rocket_sound::patch(session, module)
}

fn read_config(path: &str) -> Result<config::Config, Box<dyn Error>> {
    let file_contents = std::fs::read_to_string(path)?;

    Ok(config::parse(&file_contents)?)
}

#[no_mangle]
unsafe extern "C" fn init() -> bool {
    attach()
}

#[no_mangle]
unsafe extern "C" fn version(version: *const c_char) -> bool {
    let reported = (!version.is_null())
        .then(|| CStr::from_ptr(version).to_str().ok())
        .flatten()
        .unwrap_or("unreported");
    let supported = reported == TARGET_BUILD;
    if !supported {
        warn!("Ammo Extended targets {TARGET_BUILD}, but Modloader reported {reported}; continuing with the compiled patch addresses");
    }
    // This reports compatibility to the loader; `init` does not depend on it.
    supported
}

unsafe fn attach() -> bool {
    let module = match ProcessModule::main() {
        Ok(module) => module,
        Err(err) => {
            error!("Failed to locate game module: {err}");
            return false;
        }
    };
    // The Modloader only offers its shared Patchy service through `export_patchy!`.
    let mut patches = match PatchSession::new() {
        Ok(session) => session,
        Err(err) => {
            error!("Failed to open a Modloader patch session: {err}");
            return false;
        }
    };
    if let Err(err) = prepare_patches(&mut patches, module) {
        error!("Failed to prepare ammo patches: {err}");
        return false;
    }
    let ammo_list_rva = if cfg!(feature = "1_151") {
        0x39426e0
    } else {
        0x3a13be0
    };
    let ammo_list_begin = match module.resolve_rva(ammo_list_rva) {
        Ok(address) => address as *mut *mut Ammo,
        Err(err) => {
            error!("Failed to locate ammo list: {err}");
            return false;
        }
    };
    debug!("Ammo list begin: {ammo_list_begin:#?}");

    let ammo_list_length = (*ammo_list_begin.add(1)).offset_from(*ammo_list_begin) as usize;

    let ammo_list = slice::from_raw_parts_mut(*ammo_list_begin, ammo_list_length);

    if cfg!(debug_assertions) {
        // Seed mod-owned behavior from the vanilla spawning identifier before dumping config.
        ammo_list.iter_mut().for_each(|ammo| {
            ammo.padding_cch = ammo.caliber as u32;
            #[cfg(feature = "1_151")]
            {
                // Vanilla padding has no lifetime meaning; seed the mod's missile default.
                ammo.padding_164h = 10.0f32.to_bits();
            }
        });

        let string = config::serialize(ammo_list).unwrap();
        trace!("{string}");
    }

    debug!("Reading config file");
    let conf_ammos = read_config("Modloader/config/ammo_extended.json")
        .map_err(|err| {
            error!("Failed to read config. Encountered error: \n{err:?}");
            err
        })
        .ok();

    if let Some(config) = conf_ammos {
        let mut conf_ammos = config.ammos;

        // The shop compares configured names with the vanilla table, so it runs first.
        #[cfg(all(not(feature = "1_151"), target_os = "windows"))]
        if let Err(err) = shop::patch(&mut patches, module, ammo_list, &conf_ammos) {
            error!("Failed to prepare custom ammo shop: {err}");
            return false;
        }

        // A zero in the table means the record calls are not mapped for this build.
        let mapped = !AMMO_RECORD_CALLS.contains(&0);
        if mapped {
            let [destroy, insert, copy] = match AMMO_RECORD_CALLS.map(|rva| module.resolve_rva(rva))
            {
                [Ok(destroy), Ok(insert), Ok(copy)] => [destroy, insert, copy],
                [..] => {
                    error!("Failed to locate the ammo record calls");
                    return false;
                }
            };
            debug!("Refilling the ammo list through the game's record calls");
            refill_ammo_list(ammo_list_begin, &conf_ammos, destroy, insert, copy);

            // Shrapnel settings are keyed by record address, so they key into the rebuilt table.
            let native_ammos = slice::from_raw_parts(*ammo_list_begin, conf_ammos.len());
            if shrapnel::configure(native_ammos, &config.shrapnel) {
                if let Err(err) = shrapnel::patch(&mut patches, module) {
                    error!("Failed to prepare shrapnel patches: {err}");
                    return false;
                }
            }
        } else {
            warn!("Ammo record calls are not mapped for this build; handing the configured list to the game");
            if shrapnel::configure(&conf_ammos, &config.shrapnel) {
                if let Err(err) = shrapnel::patch(&mut patches, module) {
                    error!("Failed to prepare shrapnel patches: {err}");
                    return false;
                }
            }
        }

        if let Err(err) = patches.install_permanently() {
            error!("Failed to install ammo patches: {err}");
            return false;
        }

        if mapped {
            debug!("New ammo list set in the game's own storage");
        } else {
            // Previous behaviour: the game reads the configured buffer directly.
            *ammo_list_begin = conf_ammos.as_mut_ptr();
            *ammo_list_begin.add(1) = conf_ammos.as_mut_ptr().add(conf_ammos.len());
            std::mem::forget(conf_ammos);
            debug!("New ammo list set");
        }

        debug!(
            "Ammo patches installed (custom shop on 1.163; shrapnel hooks only when configured)"
        );

        true
    } else {
        false
    }
}

/// Refills the game's ammo vector from the config and leaves the storage to the game.
///
/// This mirrors `DefineAmmos` (`0x140256f10` on 1.163): destroy the current
/// records, reset the end, then insert every new record through the game's own
/// calls. The vector header stays consistent and game-owned, so the game can
/// still grow or free the block itself.
///
/// # Safety
/// Only call for the verified Steam executable after `DefineAmmos`, before gameplay reads the table.
unsafe fn refill_ammo_list(
    header: *mut *mut Ammo,
    ammos: &[Ammo],
    destroy: usize,
    insert: usize,
    copy: usize,
) {
    let destroy: DestroyRecord = std::mem::transmute(destroy);
    let insert: InsertRecord = std::mem::transmute(insert);
    let copy: CopyRecord = std::mem::transmute(copy);
    let mut record = *header;
    let end = *header.add(1);
    while record != end {
        destroy(record);
        record = record.add(1);
    }
    *header.add(1) = *header;
    for ammo in ammos {
        // Same choice as DefineAmmos: grow only when the block is full.
        let end = *header.add(1);
        if end == *header.add(2) {
            insert(header, end, ammo);
        } else {
            copy(end, ammo);
            *header.add(1) = end.add(1);
        }
    }
    // The game's copy skips the fields it treats as padding, and the config stores
    // data in them. A growth moves the earlier records through the same copy, so
    // they are restored on every record once the table is complete.
    let records = slice::from_raw_parts_mut(*header, ammos.len());
    for (record, ammo) in records.iter_mut().zip(ammos) {
        record.padding_4h = ammo.padding_4h;
        record.padding_cch = ammo.padding_cch;
        record.aircraft_strength_contribution = ammo.aircraft_strength_contribution;
    }
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn reports_compatibility_for_the_compiled_steam_build() {
        unsafe {
            assert_eq!(version(c"Steam 1.151".as_ptr()), cfg!(feature = "1_151"));
            assert_eq!(version(c"Steam 1.163".as_ptr()), !cfg!(feature = "1_151"));
            assert!(!version(c"Gog 1.163".as_ptr()));
            assert!(!version(c"Unknown".as_ptr()));
            assert!(!version(std::ptr::null()));
        }
    }
}
