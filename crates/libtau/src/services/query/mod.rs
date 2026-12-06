//! Query service: concurrent read-only evaluation over the shared database registry.

pub(crate) mod eval;

use std::sync::{Arc, RwLock};

use crate::expr::{AggFunc, Expr};
use crate::model::Timestamp;
use crate::services::db::{
    DbState, ExecError, LayerInfo, Registry, ensure_base_lens, ensure_lens_exists,
    ensure_single_axis,
};
use crate::value::Value;
use eval::{build_range_segments, collect_range_bounds, eval_agg, eval_lens, ttl_cutoff};

fn apply_offset_limit<T>(v: Vec<T>, offset: Option<usize>, limit: Option<usize>) -> Vec<T> {
    if offset.is_none() && limit.is_none() {
        return v;
    }
    v.into_iter()
        .skip(offset.unwrap_or(0))
        .take(limit.unwrap_or(usize::MAX))
        .collect()
}

pub(crate) struct QueryService {
    registry: Arc<RwLock<Registry>>,
}

impl QueryService {
    pub(crate) const fn new(registry: Arc<RwLock<Registry>>) -> Self {
        Self { registry }
    }

    fn active_db_arc(&self) -> Result<Arc<RwLock<DbState>>, ExecError> {
        self.registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_db_arc()
    }

    pub(crate) fn at(&self, name: &str, t: Timestamp) -> Result<Option<Value>, ExecError> {
        let db_arc = self.active_db_arc()?;
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_single_axis(&state, name, "at")?;
        if ttl_cutoff(&state, name).is_some_and(|c| t < c) {
            return Ok(None);
        }
        eval_lens(&state, name, t)
    }

    pub(crate) fn at_nd(
        &self,
        name: &str,
        ts: &[Timestamp],
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        let db_arc = self.active_db_arc()?;
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_base_lens(&state, name, "at_nd")?;
        let arity = state.axes.get(name).map_or(1, Vec::len);
        if ts.len() != arity {
            return Err(crate::services::db::arity_error(name, arity, ts.len()));
        }
        // TTL applies to the axis-0 (valid time) coordinate, matching the 1-D
        // `at` semantics.
        if let (Some(cutoff), Some(&t0)) = (ttl_cutoff(&state, name), ts.first())
            && t0 < cutoff
        {
            return Ok(None);
        }
        Ok(state.db.get(name, ts, as_of))
    }

    /// Point lookup at valid time `t` as of transaction time `as_of`.
    ///
    /// TTL is deliberately NOT applied: `at_as_of` is a bitemporal query, and
    /// history (including expired-by-TTL data) must stay queryable as of any
    /// past transaction time. The point lookup `at` and the range scans apply
    /// TTL; this method and `history` do not.
    pub(crate) fn at_as_of(
        &self,
        name: &str,
        t: Timestamp,
        as_of: i64,
    ) -> Result<Option<Value>, ExecError> {
        let db_arc = self.active_db_arc()?;
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_base_lens(&state, name, "at_as_of")?;
        ensure_single_axis(&state, name, "at_as_of")?;
        Ok(state.db.get(name, &[t], Some(as_of)))
    }

    pub(crate) fn at_layer(
        &self,
        name: &str,
        t: Timestamp,
        layer_id: u64,
    ) -> Result<Option<Value>, ExecError> {
        let db_arc = self.active_db_arc()?;
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_base_lens(&state, name, "at_layer")?;
        ensure_single_axis(&state, name, "at_layer")?;
        // TTL applies to the pinned lookup the same way it applies to `at`,
        // so a TTL'd lens hides pre-cutoff data regardless of access path.
        if ttl_cutoff(&state, name).is_some_and(|c| t < c) {
            return Ok(None);
        }
        Ok(state
            .db
            .layers(name)
            .as_deref()
            .and_then(|ls| ls.iter().find(|l| l.id == layer_id))
            .and_then(|l| l.at(t))
            .cloned())
    }

    /// Per-layer metadata for `HISTORY`, optionally filtered to layers
    /// overlapping `range`.
    ///
    /// TTL is deliberately NOT applied: bitemporal history must remain fully
    /// queryable, including layers whose valid time has expired by TTL. The
    /// point lookups (`at`, `at_nd`, `at_layer`) and range scans
    /// (`range`, `range_nd`, `reduce`) do apply TTL.
    pub(crate) fn history(
        &self,
        name: &str,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<Vec<LayerInfo>, ExecError> {
        let db_arc = self.active_db_arc()?;
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_lens_exists(&state, name)?;
        Ok(state
            .db
            .layer_infos(name)
            .into_iter()
            .filter(|(_, _, min_start, max_end, _)| match range {
                Some((start, end)) => *max_end > start && *min_start < end,
                None => true,
            })
            .map(
                |(id, written_at, min_start, max_end, tau_count)| LayerInfo {
                    id,
                    written_at,
                    min_start,
                    max_end,
                    tau_count,
                },
            )
            .collect())
    }

    pub(crate) fn range(
        &self,
        name: &str,
        start: Timestamp,
        end: Timestamp,
        filter: Option<&Expr>,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Vec<(Timestamp, Timestamp, Value)>, ExecError> {
        if start >= end {
            return Err(ExecError::InvalidRange);
        }
        let db_arc = self.active_db_arc()?;
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_lens_exists(&state, name)?;
        ensure_single_axis(&state, name, "range")?;
        let effective_start = ttl_cutoff(&state, name).map_or(start, |c| start.max(c));
        if effective_start >= end {
            return Ok(vec![]);
        }
        if filter.is_none() && state.base_types.contains_key(name) {
            let out = state.db.scan(name, effective_start, end, &[], None);
            return Ok(apply_offset_limit(out, offset, limit));
        }
        let (bounds, layers_snap) =
            collect_range_bounds(&state, name, effective_start, end, filter)?;
        let out = build_range_segments(&state, name, &bounds, layers_snap.as_deref(), filter)?;
        Ok(apply_offset_limit(out, offset, limit))
    }

    pub(crate) fn range_nd(
        &self,
        name: &str,
        start: Timestamp,
        end: Timestamp,
        fixed: &[Timestamp],
    ) -> Result<Vec<(Timestamp, Timestamp, Value)>, ExecError> {
        if start >= end {
            return Err(ExecError::InvalidRange);
        }
        let db_arc = self.active_db_arc()?;
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_base_lens(&state, name, "range_nd")?;
        let arity = state.axes.get(name).map_or(1, Vec::len);
        let supplied = fixed.len().saturating_add(1);
        if supplied != arity {
            return Err(crate::services::db::arity_error(name, arity, supplied));
        }
        // TTL applies to the axis-0 (valid time) scan window, matching the
        // 1-D `range` semantics: the effective start never precedes the cutoff.
        let effective_start = ttl_cutoff(&state, name).map_or(start, |c| start.max(c));
        if effective_start >= end {
            return Ok(vec![]);
        }
        Ok(state.db.scan(name, effective_start, end, fixed, None))
    }

    pub(crate) fn reduce(
        &self,
        name: &str,
        start: Timestamp,
        end: Timestamp,
        func: AggFunc,
    ) -> Result<Option<Value>, ExecError> {
        if start >= end {
            return Err(ExecError::InvalidRange);
        }
        let db_arc = self.active_db_arc()?;
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_lens_exists(&state, name)?;
        ensure_single_axis(&state, name, "reduce")?;
        let effective_start = ttl_cutoff(&state, name).map_or(start, |c| start.max(c));
        if effective_start >= end {
            return Ok(None);
        }
        eval_agg(&state, name, func, effective_start, end)
    }

    pub(crate) fn databases(&self) -> Vec<String> {
        let reg = self
            .registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<String> = reg.databases.keys().cloned().collect();
        names.sort();
        names
    }

    pub(crate) fn lenses(&self) -> Result<Vec<String>, ExecError> {
        let db_arc = self.active_db_arc()?;
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<String> = state
            .base_types
            .keys()
            .chain(state.derived.keys())
            .cloned()
            .collect();
        names.sort();
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arithmetic_side_effects)]
    use crate::engine::Tau;
    use crate::expr::Type;
    use crate::value::Value;

    #[test]
    fn ttl_hides_pre_cutoff_nd_data_but_history_keeps_it() {
        let engine = Tau::in_memory();
        // now_secs() == 2000; a 10 s TTL puts the cutoff at valid time 1990.
        engine.clock().set_fixed_now_ms(2_000_000);
        // TTL is a 1-D feature, but the nd accessors must honor it too.
        let x = engine.create_lens("x", Type::Int).unwrap();
        x.append_batch(vec![(0, 100, Value::Int(1)), (2_500, 2_600, Value::Int(2))])
            .unwrap();
        x.set_ttl(10).unwrap();

        // at_nd hides the pre-cutoff interval, shows the post-cutoff one.
        assert_eq!(x.at_nd(&[50], None).unwrap(), None);
        assert_eq!(x.at_nd(&[2_550], None).unwrap(), Some(Value::Int(2)));

        // range_nd over the pre-cutoff window is empty; the cutoff clamps
        // the effective start.
        assert!(x.range_nd(0, 100, &[]).unwrap().is_empty());
        assert_eq!(
            x.range_nd(1_000, 2_600, &[]).unwrap(),
            vec![(2_500, 2_600, Value::Int(2))]
        );

        // history is bitemporal: TTL never hides layers from it.
        let layers = x.history(None).unwrap();
        assert_eq!(layers.len(), 1);
    }

    #[test]
    fn ttl_hides_pre_cutoff_data_in_at_layer_but_history_keeps_it() {
        let engine = Tau::in_memory();
        engine.clock().set_fixed_now_ms(2_000_000);
        let x = engine.create_lens("x", Type::Int).unwrap();
        x.append(0, 100, 7).unwrap();
        x.set_ttl(10).unwrap();

        let layers = x.history(None).unwrap();
        let id = layers.first().unwrap().id;
        // The point lookup and the pinned-layer lookup agree on the cutoff.
        assert_eq!(x.at(50).unwrap(), None);
        assert_eq!(x.at_layer(50, id).unwrap(), None);
        // ...while history still reports the layer.
        assert_eq!(x.history(None).unwrap().len(), 1);
    }
}
