pub mod cat_spawner;
pub mod natural_spawner;
pub mod patrol_spawner;
pub mod phantom_spawner;
pub mod village_siege;
pub mod wandering_trader_spawner;

/// The random source of natural spawning. Tests can seed it to compare two runs mob by mob.
pub(crate) struct SpawnRng(rand::rngs::ThreadRng);

pub(crate) fn spawn_rng() -> SpawnRng {
    SpawnRng(rand::rng())
}

#[cfg(test)]
thread_local! {
    pub(crate) static SEEDED_SPAWNS: std::cell::RefCell<Option<rand::rngs::StdRng>> =
        const { std::cell::RefCell::new(None) };
}

/// Whether a test is comparing seeded runs on this thread.
#[cfg(test)]
pub(crate) fn is_seeded() -> bool {
    SEEDED_SPAWNS.with_borrow(Option::is_some)
}

/// Whether a test is comparing seeded runs on this thread.
#[cfg(not(test))]
pub(crate) const fn is_seeded() -> bool {
    false
}

impl SpawnRng {
    fn with<T>(&mut self, draw: impl FnOnce(&mut dyn rand::Rng) -> T) -> T {
        #[cfg(test)]
        if SEEDED_SPAWNS.with_borrow(Option::is_some) {
            return SEEDED_SPAWNS.with_borrow_mut(|seeded| {
                draw(seeded.as_mut().map_or(&mut self.0, |seeded| seeded))
            });
        }
        draw(&mut self.0)
    }
}

impl rand::TryRng for SpawnRng {
    type Error = std::convert::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(self.with(|rng| rng.next_u32()))
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(self.with(|rng| rng.next_u64()))
    }

    fn try_fill_bytes(&mut self, destination: &mut [u8]) -> Result<(), Self::Error> {
        self.with(|rng| rng.fill_bytes(destination));
        Ok(())
    }
}
