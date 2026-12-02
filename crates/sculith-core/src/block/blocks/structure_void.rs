use sculith_macros::sculith_block;

use crate::block::BlockBehaviour;

#[sculith_block("minecraft:structure_void")]
pub struct StructureVoidBlock;

impl BlockBehaviour for StructureVoidBlock {}
