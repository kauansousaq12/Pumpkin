use std::time::Duration;

use pumpkin_data::{dimension::Dimension, poi_type::PoiType};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::poi::{POI_TYPE_NETHER_PORTAL, PoiStorage};

use crate::{entity::ai::test_support, server::save_point::SavePoints};

/// A crash after a save point must not lose a portal, and the POIs on disk are the ones of
/// the instant the chunks were copied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_point_writes_the_portals_it_copied() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = test_support::server(&folder).await?;
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let poi_folder = world.level.level_folder.poi_folder.clone();
    let region = poi_folder.join("r.0.0.mca");
    let portal = BlockPos::new(8, 64, 8);

    world
        .portal_poi
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .add_poi(portal, PoiType::NetherPortal);
    SavePoints::run(&server).await;
    // Broken after the copy: it belongs to the next point.
    world
        .portal_poi
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&portal);

    tokio::time::timeout(Duration::from_secs(5), async {
        while !region.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let on_disk =
        PoiStorage::new(poi_folder).get_in_square(portal, 16, Some(POI_TYPE_NETHER_PORTAL));
    assert_eq!(on_disk, vec![portal]);

    server.shutdown().await;
    Ok(())
}
