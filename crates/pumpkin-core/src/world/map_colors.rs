//! The colours of a chunk as a map shows them, for plugins that draw their own.

use pumpkin_data::Block;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_world::chunk::{ChunkData, ChunkHeightmapType};

use super::World;

impl World {
    /// Nine map colour ids of the chunk at `pos`, three rows of three, west to east and north
    /// to south: in each part of 5 or 6 blocks a side, the colour seen most often from above.
    /// A column shows its highest block that has a colour, and 0 when none has.
    ///
    /// Never generates nor loads into the world: `None` when the chunk does not exist, cannot
    /// be read or was left half generated.
    pub async fn map_colors(&self, pos: Vector2<i32>) -> Option<[u8; 9]> {
        let chunk = self.level.peek_full_chunk(pos).await?;
        Some(colors_of(
            &chunk,
            self.dimension.min_y,
            self.dimension.height,
        ))
    }
}

fn colors_of(chunk: &ChunkData, min_y: i32, height: i32) -> [u8; 9] {
    std::array::from_fn(|part| {
        let (column, row) = (part % 3, part / 3);
        let mut seen = [0u16; 256];
        let mut most = 0u8;
        for z in row * 16 / 3..(row + 1) * 16 / 3 {
            for x in column * 16 / 3..(column + 1) * 16 / 3 {
                let color = color_of_column(chunk, x, z, min_y, height);
                let times = &mut seen[usize::from(color)];
                *times += 1;
                // On a tie the colour that got there first stays.
                if *times > seen[usize::from(most)] {
                    most = color;
                }
            }
        }
        most
    })
}

fn color_of_column(chunk: &ChunkData, x: usize, z: usize, min_y: i32, height: i32) -> u8 {
    let mut top = chunk
        .heightmap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(ChunkHeightmapType::WorldSurface, x as i32, z as i32, min_y);
    if top < min_y {
        top = min_y + height - 1;
    }
    (min_y..=top.min(min_y + height - 1))
        .rev()
        .filter_map(|y| chunk.section.get_block_absolute_y(x, y, z))
        .map(|state| Block::from_state_id(state).map_color)
        .find(|color| *color != 0)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use pumpkin_data::{Block, chunk::ChunkStatus, dimension::Dimension};
    use pumpkin_util::math::{position::BlockPos, vector2::Vector2};
    use pumpkin_world::{
        chunk::{
            ChunkData,
            io::{Dirtiable, FileIO},
        },
        world::BlockFlags,
    };

    use crate::entity::ai::test_support;

    #[tokio::test(flavor = "multi_thread")]
    async fn each_part_takes_its_commonest_colour_from_above()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let set = |x, y, z, block: &Block| {
            world.set_block_state(
                &BlockPos::new(x, y, z),
                block.default_state.id,
                BlockFlags::NOTIFY_LISTENERS,
            );
        };
        // North-west part, 5 by 5: stone, with 13 of its columns covered in water.
        for x in 0..5 {
            for z in 0..5 {
                set(x, 70, z, &Block::STONE);
                if z * 5 + x < 13 {
                    set(x, 71, z, &Block::WATER);
                }
            }
        }
        // South-east part: glass over sand does not hide the sand.
        for x in 10..16 {
            for z in 10..16 {
                set(x, 70, z, &Block::SAND);
                set(x, 75, z, &Block::GLASS);
            }
        }

        let colors = world
            .map_colors(Vector2::new(0, 0))
            .await
            .ok_or("No colours")?;

        let mut expected = [0; 9];
        expected[0] = Block::WATER.map_color;
        expected[8] = Block::SAND.map_color;
        assert_eq!(colors, expected);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_chunk_that_does_not_exist_is_not_generated() -> Result<(), Box<dyn std::error::Error>>
    {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let far = Vector2::new(5000, 5000);

        assert!(world.map_colors(far).await.is_none());
        assert!(!world.level.is_chunk_generated(far).await);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saved_chunks_are_read_without_staying_loaded() -> Result<(), Box<dyn std::error::Error>>
    {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let level = &world.level;
        // 2,000 chunks, far from everyone.
        let far: Vec<_> = (0..2000)
            .map(|i| Vector2::new(3000 + i % 50, 3000 + i / 50))
            .collect();
        let chunks = far
            .iter()
            .map(|pos| {
                let chunk = ChunkData::empty_sync(pos.x, pos.y);
                chunk.mark_dirty(true);
                (*pos, chunk)
            })
            .collect();
        level
            .chunk_saver
            .save_chunks(&level.level_folder, chunks)
            .await?;
        level.chunk_saver.flush_all().await;
        let before = level.loaded_chunks.len();

        for pos in &far {
            assert!(world.map_colors(*pos).await.is_some(), "{pos:?}");
        }

        assert_eq!(level.loaded_chunks.len(), before);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_half_generated_chunk_has_no_colours_and_stays_as_it_was()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let level = &world.level;
        let pos = Vector2::new(4000, 4000);
        let mut half = ChunkData::empty(pos.x, pos.y);
        half.status = ChunkStatus::Terrain;
        half.mark_dirty(true);
        level
            .chunk_saver
            .save_chunks(&level.level_folder, vec![(pos, std::sync::Arc::new(half))])
            .await?;
        level.chunk_saver.flush_all().await;
        let region = level.level_folder.region_folder.clone();
        let stored = || -> std::io::Result<Vec<Vec<u8>>> {
            std::fs::read_dir(&region)?
                .map(|file| std::fs::read(file?.path()))
                .collect()
        };
        let before = stored()?;

        assert!(world.map_colors(pos).await.is_none());

        level.chunk_saver.flush_all().await;
        assert!(!before.is_empty());
        assert_eq!(stored()?, before);
        assert!(!level.is_chunk_loaded(&pos));
        world.level.shutdown().await;
        Ok(())
    }
}
