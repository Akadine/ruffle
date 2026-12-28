use crate::backend::locale::LocaleBackend;
use crate::player_state::AvmRngState;

// https://github.com/adobe/avmplus/blob/858d034a3bd3a54d9b70909386435cf4aec81d21/core/MathUtils.cpp#L1546
const C1: i32 = 1376312589;
const C2: i32 = 789221;
const C3: i32 = 15731;
const K_RANDOM_PURE_MAX: i32 = 0x7FFFFFFF;

const U_XOR_MASK: u32 = 0x48000000;

// This struct should not be cloned or copied.
#[derive(Debug)]
pub struct AvmRng {
    seed: u32,
    seeded: bool,
    u_value: u32,
    draw_count: u64,
}

impl Default for AvmRng {
    fn default() -> Self {
        Self {
            seed: 0,
            seeded: false,
            u_value: 0,
            draw_count: 0,
        }
    }
}

impl AvmRng {
    /// Create a generator with a seed selected at Player startup.
    pub(crate) fn new(locale: &dyn LocaleBackend) -> Self {
        Self::from_seed(get_seed(locale))
    }

    fn from_seed(seed: u32) -> Self {
        Self {
            seed,
            seeded: true,
            u_value: seed,
            draw_count: 0,
        }
    }

    fn init_with_seed(&mut self, seed: u32) {
        self.seed = seed;
        self.seeded = true;
        self.u_value = seed;
    }

    fn random_fast_next(&mut self) -> i32 {
        self.u_value = Self::step_lfsr(self.u_value);
        self.u_value as i32
    }

    fn random_pure_hasher(&self, mut i_seed: i32) -> i32 {
        i_seed = ((i_seed << 13) ^ i_seed).wrapping_sub(i_seed >> 21);

        let mut i_result = i_seed.wrapping_mul(i_seed);
        i_result = i_result.wrapping_mul(C3);
        i_result = i_result.wrapping_add(C2);
        i_result = i_result.wrapping_mul(i_seed);
        i_result = i_result.wrapping_add(C1);
        i_result &= K_RANDOM_PURE_MAX;

        i_result = i_result.wrapping_add(i_seed);

        i_result = ((i_result << 13) ^ i_result).wrapping_sub(i_result >> 21);

        i_result
    }

    pub fn generate_random_number(&mut self, locale: &dyn LocaleBackend) -> i32 {
        // In avmplus, RNG is initialized on first use.
        if !self.seeded {
            let seed = get_seed(locale);
            self.init_with_seed(seed);
        }

        let mut a_num = self.random_fast_next();

        a_num = self.random_pure_hasher(a_num.wrapping_mul(71));

        self.draw_count += 1;
        a_num & K_RANDOM_PURE_MAX
    }

    /// Return deterministic generator state for the opt-in debug worker.
    pub fn debug_state(&self) -> (u64, u32, u32) {
        (self.draw_count, self.seed, self.u_value)
    }

    /// Capture the deterministic generator fields needed by a runtime snapshot.
    pub(crate) fn snapshot_state(&self) -> AvmRngState {
        AvmRngState::new(self.seeded.then_some(self.seed), self.draw_count)
    }

    /// Restore the deterministic generator fields from a validated snapshot.
    pub(crate) fn restore_state(&mut self, state: AvmRngState) {
        self.seeded = state.seed.is_some();
        self.seed = state.seed.unwrap_or_default();
        self.u_value = self.seed;
        self.draw_count = 0;
        if self.seeded {
            self.advance_by(state.draw_count);
        }
    }

    /// Skip a deterministic number of LFSR transitions without serializing its internal value.
    fn advance_by(&mut self, mut count: u64) {
        let draw_count = count;
        let mut transform = std::array::from_fn(|bit| Self::step_lfsr(1 << bit));
        while count != 0 {
            if count & 1 != 0 {
                self.u_value = Self::apply_transform(&transform, self.u_value);
            }
            let previous = transform;
            transform = std::array::from_fn(|bit| Self::apply_transform(&previous, previous[bit]));
            count >>= 1;
        }
        self.draw_count = draw_count;
    }

    fn step_lfsr(value: u32) -> u32 {
        if value & 1 != 0 {
            (value >> 1) ^ U_XOR_MASK
        } else {
            value >> 1
        }
    }

    fn apply_transform(transform: &[u32; 32], value: u32) -> u32 {
        let mut result = 0;
        let mut bits = value;
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            result ^= transform[bit];
            bits &= bits - 1;
        }
        result
    }
}

// https://github.com/adobe-flash/avmplus/blob/65a05927767f3735db37823eebf7d743531f5d37/VMPI/PosixSpecificUtils.cpp#L18
fn get_seed(locale: &dyn LocaleBackend) -> u32 {
    // Opt-in shared seed: a dual-engine probe pins both players to the same
    // generator start value so RNG-driven behaviour can be compared without
    // drift. Unset keeps the reference's clock-derived seed.
    if let Ok(seed) = std::env::var("RUFFLE_AVM1_RNG_SEED") {
        if let Ok(parsed) = seed.trim().parse::<u32>() {
            return nonzero_seed(parsed);
        }
    }

    nonzero_seed(locale.get_current_date_time().timestamp_micros() as u32)
}

fn nonzero_seed(seed: u32) -> u32 {
    if seed == 0 { 0x9e3779b9 } else { seed }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::locale::DefaultLocaleBackend;

    #[test]
    fn seed_and_draw_count_restore_the_next_random_number() {
        let locale = DefaultLocaleBackend::new();
        let mut original = AvmRng::from_seed(123_456);
        for _ in 0..10_003 {
            original.generate_random_number(&locale);
        }
        let state = original.snapshot_state();
        let expected_next = original.generate_random_number(&locale);

        let mut restored = AvmRng::default();
        restored.restore_state(state);
        assert_eq!(restored.generate_random_number(&locale), expected_next);
        assert_eq!(
            restored.snapshot_state(),
            AvmRngState::new(Some(123_456), 10_004)
        );
    }

    #[test]
    fn unseeded_rng_state_has_no_draws() {
        assert_eq!(AvmRng::default().snapshot_state(), AvmRngState::default());
    }
}
