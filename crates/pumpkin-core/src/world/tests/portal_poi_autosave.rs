use std::time::Duration;

use pumpkin_data::{dimension::Dimension, poi_type::PoiType};
use pumpkin_util::math::position::BlockPos;

use crate::entity::ai::test_support;

/// A crash after an autosave must not lose a portal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autosave_writes_new_portals() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    assert!(world.level.autosave_ticks > 0);
    let region = world.level.level_folder.poi_folder.join("r.0.0.mca");

    world
        .portal_poi
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .add_poi(BlockPos::new(8, 64, 8), PoiType::NetherPortal);
    world
        .level_time
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .world_age = world.level.autosave_ticks as i64 - 1;
    world.tick_environment();

    tokio::time::timeout(Duration::from_secs(5), async {
        while !region.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;

    server.shutdown().await;
    Ok(())
}
