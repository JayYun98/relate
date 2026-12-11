use relate_core::{tokens::WorkspaceCharge, Result};
use relate_names::SmallName;

use crate::hash_seed::IdMap;
use crate::memory::id_map_heap;

type Hit = (SmallName, f64);

/// Sparse evidence owned by one COMBINE fetch. Consumers look up only ids
/// in its emitted candidate list, so a child's LIMIT also cuts its evidence.
pub(super) struct SourceScores {
    by_id: IdMap<i64, Vec<Hit>>,
    hit_capacity: usize,
    charge: WorkspaceCharge,
}

impl SourceScores {
    pub(super) fn empty() -> Self {
        Self {
            by_id: IdMap::default(),
            hit_capacity: 0,
            charge: WorkspaceCharge::empty(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    pub(super) fn hits(&self, id: i64) -> &[Hit] {
        self.by_id.get(&id).map_or(&[], Vec::as_slice)
    }

    pub(super) fn record(
        &mut self,
        id: i64,
        alias: Option<&SmallName>,
        score: f64,
        child: &Self,
    ) -> Result<()> {
        let inherited = child.hits(id);
        if alias.is_none() && inherited.is_empty() {
            return Ok(());
        }
        let old_slots = self.by_id.capacity();
        let hits = self.by_id.entry(id).or_default();
        let old_capacity = hits.capacity();
        hits.reserve(inherited.len() + usize::from(alias.is_some()));
        hits.extend_from_slice(inherited);
        hits.extend(alias.map(|name| (name.clone(), score)));
        let added_capacity = hits.capacity() - old_capacity;
        if added_capacity != 0 || self.by_id.capacity() != old_slots {
            // Charge allocation growth while the child's evidence is still
            // live. Cloned names share spilled strings with the query plan.
            const SLOT_BYTES: u64 = (std::mem::size_of::<(i64, Vec<Hit>)>() + 1) as u64;
            self.hit_capacity += added_capacity;
            self.charge.resize_with(|| {
                id_map_heap(self.by_id.len(), SLOT_BYTES).saturating_add(
                    (self.hit_capacity as u64).saturating_mul(std::mem::size_of::<Hit>() as u64),
                )
            })?;
        }
        Ok(())
    }
}
