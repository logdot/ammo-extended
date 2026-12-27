//! Pins engine thresholds that the game lazily derives from named vanilla ammo entries.
//!
//! `Body_Draw` builds the tracer length and width size classes from the `explosive_power` of `ITEM_AMMO_57MM`, `ITEM_AMMO_100MM`, `ITEM_AMMO_130MM`, `ITEM_AMMO_180MM` and `ITEM_AMMO_203MM` on the first tracer draw and caches them in five global floats.
//! `Weapon_FlakInterceptScan` does the same for its threat threshold from `ITEM_AMMO_100MM` (and an `ITEM_AMMO_180MM` init guard on Steam 1.163).
//! Both look the entries up by name through `FindAmmoIndex`, so an entry whose `explosive_power` is edited, or whose name is missing and resolves to row 0 (`ITEM_UNDEF`, `explosive_power 0.0`), changes the shared threshold for every projectile.
//! For example, `ITEM_AMMO_100MM` with `explosive_power: 0.0` makes every 37 mm shell pass the 100 mm tracer width test.
//!
//! Writing the vanilla values into the cache globals before gameplay starts skips the game's lazy lookup and keeps the engine rules independent of the configured ammo table.
//!
//! Sites:
//!
//! ```text
//! Steam 1.163                                  Steam 1.151
//! 1403eefa0..1403eefb0 tracer thresholds       1403ac5b0..1403ac5c0 tracer thresholds
//! 1403ef040, 1403ef044 flak thresholds         1403ac650 flak threshold
//! ```

use patchy::ProcessModule;

/// Cached globals and their vanilla values: `(RVA, value)`.
#[cfg(feature = "1_151")]
const CACHES: &[(usize, f32)] = &[
    (0x3ac5b0, 2.0),   // ITEM_AMMO_57MM explosive_power
    (0x3ac5b4, 14.0),  // ITEM_AMMO_100MM explosive_power
    (0x3ac5b8, 20.0),  // ITEM_AMMO_130MM explosive_power
    (0x3ac5bc, 82.0),  // ITEM_AMMO_180MM explosive_power
    (0x3ac5c0, 118.0), // ITEM_AMMO_203MM explosive_power
    (0x3ac650, 14.0),  // flak threat threshold (ITEM_AMMO_100MM)
];

/// Cached globals and their vanilla values: `(RVA, value)`.
#[cfg(not(feature = "1_151"))]
const CACHES: &[(usize, f32)] = &[
    (0x3eefa0, 2.0),   // ITEM_AMMO_57MM explosive_power
    (0x3eefa4, 14.0),  // ITEM_AMMO_100MM explosive_power
    (0x3eefa8, 20.0),  // ITEM_AMMO_130MM explosive_power
    (0x3eefac, 82.0),  // ITEM_AMMO_180MM explosive_power
    (0x3eefb0, 118.0), // ITEM_AMMO_203MM explosive_power
    (0x3ef040, 14.0),  // flak threat threshold (ITEM_AMMO_100MM)
    (0x3ef044, 82.0),  // flak threshold init guard (ITEM_AMMO_180MM)
];

/// Writes the vanilla values into the game's lazy cache globals.
///
/// # Safety
///
/// Must run against the game version selected by the `1_151` feature, before any tracer or flak scan runs.
pub unsafe fn pin(module: ProcessModule) -> patchy::Result<()> {
    for &(rva, value) in CACHES {
        let address = module.resolve_rva(rva)?;

        // SAFETY: the address is a writable global float in the game module.
        unsafe {
            (address as *mut f32).write(value);
        }
    }

    log::debug!("Pinned vanilla tracer/flak threshold caches");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_values_are_the_vanilla_named_ammos() {
        assert_eq!(CACHES[0].1, 2.0);
        assert_eq!(CACHES[1].1, 14.0);
        assert_eq!(CACHES[2].1, 20.0);
        assert_eq!(CACHES[3].1, 82.0);
        assert_eq!(CACHES[4].1, 118.0);

        // No duplicate global addresses.
        for (index, (rva, _)) in CACHES.iter().enumerate() {
            assert!(!CACHES[..index].iter().any(|(other, _)| other == rva));
        }
    }

    #[test]
    fn cache_addresses_match_the_game_versions() {
        #[cfg(feature = "1_151")]
        {
            assert_eq!(CACHES.len(), 6);
            assert_eq!(CACHES[0].0, 0x3ac5b0);
            assert_eq!(CACHES[4].0, 0x3ac5c0);
            assert_eq!(CACHES[5], (0x3ac650, 14.0));
        }
        #[cfg(not(feature = "1_151"))]
        {
            assert_eq!(CACHES.len(), 7);
            assert_eq!(CACHES[0].0, 0x3eefa0);
            assert_eq!(CACHES[4].0, 0x3eefb0);
            assert_eq!(CACHES[5], (0x3ef040, 14.0));
            assert_eq!(CACHES[6], (0x3ef044, 82.0));
        }
    }
}
