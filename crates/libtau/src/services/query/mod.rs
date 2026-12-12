//! Query service: concurrent read-only evaluation over the shared database registry.

pub(crate) mod eval;

use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

use crate::expr::{AggFunc, Expr};
use crate::info::{DatabaseInfo, LensInfo, LensKind};
use crate::model::Timestamp;
use crate::services::db::{
    Database, DbState, ExecError, LayerInfo, Registry, ensure_base_lens, ensure_lens_exists,
    ensure_schemas_replayed, ensure_single_axis,
};
use crate::value::Value;
use eval::{
    build_range_segments, build_range_segments_as_of, collect_range_bounds, eval_agg_as_of,
    eval_lens, eval_lens_as_of, ttl_cutoff,
};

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

/// A WAL-backed snapshot that can serve base data while schema ops are
/// still parked unreplayed.
struct FastServe {
    db: Database<Value>,
    arity: usize,
}

/// True when a parked op sets or unsets TTL on this lens. Fast serving
/// must not bypass a TTL the maps do not know about yet.
fn pending_ttl_for(state: &DbState, name: &str) -> bool {
    let Some(ops) = &state.pending_schemas else {
        return false;
    };
    ops.iter().any(|raw| {
        matches!(
            crate::schema::SchemaOp::decode(raw),
            Some(
                crate::schema::SchemaOp::SetTtl { name: n, .. }
                    | crate::schema::SchemaOp::UnsetTtl { name: n },
            )
                if n == name
        )
    })
}

/// Snapshot for serving `name` from WAL data before its schema ops replay.
/// Only for lenses unknown to the schema maps with stored layers and no
/// parked TTL op.
fn fast_serve(state: &DbState, name: &str) -> Option<FastServe> {
    if state.pending_schemas.is_none()
        || state.base_types.contains_key(name)
        || state.derived.contains_key(name)
        || state.xderived.contains_key(name)
        || pending_ttl_for(state, name)
    {
        return None;
    }
    let layers = state.db.layers(name)?;
    let arity = layers
        .iter()
        .find_map(|layer| layer.taus.first().map(crate::model::Tau::arity))?;
    Some(FastServe {
        db: state.db.clone(),
        arity,
    })
}

fn fast_serve_arc(db_arc: &Arc<RwLock<DbState>>, name: &str) -> Option<FastServe> {
    let state = db_arc
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    fast_serve(&state, name)
}

fn database_info_in_arc(
    db_arc: &Arc<RwLock<DbState>>,
    name: &str,
    active: bool,
) -> Result<DatabaseInfo, ExecError> {
    crate::services::db::refresh_db_arc(db_arc)?;
    ensure_schemas_replayed(db_arc);
    let state = db_arc
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut names: BTreeSet<String> = state.base_types.keys().cloned().collect();
    names.extend(state.derived.keys().cloned());
    let mut lenses = Vec::with_capacity(names.len());
    for lens_name in &names {
        lenses.push(lens_info_in_state(&state, lens_name, None)?);
    }
    Ok(DatabaseInfo {
        name: name.to_string(),
        active,
        lenses,
    })
}

/// Build the [`LensInfo`] for `name` from one consistent state snapshot.
/// Live info applies TTL; a pinned view bypasses it, like the range scans.
fn lens_info_in_state(
    state: &DbState,
    name: &str,
    as_of: Option<i64>,
) -> Result<LensInfo, ExecError> {
    ensure_lens_exists(state, name)?;
    let kind = if state.xderived.contains_key(name) {
        LensKind::Materialised
    } else if state.base_types.contains_key(name) {
        LensKind::Base
    } else {
        LensKind::Derived
    };
    let dtype = state.base_types.get(name).copied();
    let axes = state.axes.get(name).cloned().unwrap_or_default();
    let ttl_secs = state.ttl_secs.get(name).copied();

    let layers = state.db.layers(name);
    let (layer_count, stored_taus, first_written_at, last_written_at, stored_from, stored_to) =
        layers.as_deref().map_or_else(
            || (0, 0, None, None, None, None),
            |ls| {
                let mut stored = 0usize;
                let mut first: Option<i64> = None;
                let mut last: Option<i64> = None;
                let mut from: Option<Timestamp> = None;
                let mut to: Option<Timestamp> = None;
                for layer in ls {
                    stored = stored.saturating_add(layer.taus.len());
                    first = Some(first.map_or(layer.written_at, |f| f.min(layer.written_at)));
                    last = Some(last.map_or(layer.written_at, |l| l.max(layer.written_at)));
                    if !layer.taus.is_empty() {
                        from = Some(from.map_or(layer.min_start, |f| f.min(layer.min_start)));
                        to = Some(to.map_or(layer.max_end, |t| t.max(layer.max_end)));
                    }
                }
                (ls.len(), stored, first, last, from, to)
            },
        );

    // Multi-axis lenses have no single resolved segment list, so they
    // report storage facts and axis-0 extent only.
    if !axes.is_empty() {
        return Ok(LensInfo {
            name: name.to_string(),
            kind,
            dtype,
            axes,
            ttl_secs,
            as_of,
            layers: layer_count,
            stored_taus,
            first_written_at,
            last_written_at,
            valid_from: stored_from,
            valid_to: stored_to,
            segments: 0,
            covered: 0,
            null_segments: 0,
            stats: None,
        });
    }

    let start = match as_of {
        Some(_) => Timestamp::MIN,
        None => ttl_cutoff(state, name).unwrap_or(Timestamp::MIN),
    };
    let (bounds, snap) = collect_range_bounds(state, name, start, Timestamp::MAX, None)?;
    let segments = match as_of {
        Some(a) => build_range_segments_as_of(state, name, &bounds, None, a)?,
        None => build_range_segments(state, name, &bounds, snap.as_deref(), None)?,
    };
    let covered = segments.iter().fold(0i64, |acc, (s, e, _)| {
        acc.saturating_add(e.saturating_sub(*s))
    });
    let null_segments = segments
        .iter()
        .filter(|(_, _, v)| *v == Value::Null)
        .count();
    let valid_from = segments.first().map(|(s, _, _)| *s);
    let valid_to = segments.last().map(|(_, e, _)| *e);
    let value_stats = crate::info::stats_from_segments(&segments, dtype);
    Ok(LensInfo {
        name: name.to_string(),
        kind,
        dtype,
        axes,
        ttl_secs,
        as_of,
        layers: layer_count,
        stored_taus,
        first_written_at,
        last_written_at,
        valid_from,
        valid_to,
        segments: segments.len(),
        covered,
        null_segments,
        stats: Some(value_stats),
    })
}

/// Optional modifiers for a 1-D range scan.
#[derive(Clone, Copy)]
pub(crate) struct RangeParams<'a> {
    pub(crate) filter: Option<&'a Expr>,
    pub(crate) limit: Option<usize>,
    pub(crate) offset: Option<usize>,
    pub(crate) as_of: Option<i64>,
}

impl QueryService {
    pub(crate) const fn new(registry: Arc<RwLock<Registry>>) -> Self {
        Self { registry }
    }

    fn active_db_arc(&self) -> Result<Arc<RwLock<DbState>>, ExecError> {
        let arc = self
            .registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_db_arc()?;
        crate::services::db::refresh_db_arc(&arc)?;
        Ok(arc)
    }

    pub(crate) fn at(&self, name: &str, t: Timestamp) -> Result<Option<Value>, ExecError> {
        let db_arc = self.active_db_arc()?;
        if let Some(fast) = fast_serve_arc(&db_arc, name)
            && fast.arity == 1
        {
            return Ok(fast.db.at_name(name, t));
        }
        ensure_schemas_replayed(&db_arc);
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
        if let Some(fast) = fast_serve_arc(&db_arc, name)
            && fast.arity == ts.len()
        {
            return Ok(fast.db.get(name, ts, as_of));
        }
        ensure_schemas_replayed(&db_arc);
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_lens_exists(&state, name)?;
        let arity = state.axes.get(name).map_or(1, Vec::len);
        if ts.len() != arity {
            return Err(crate::services::db::arity_error(name, arity, ts.len()));
        }
        // TTL applies to the axis-0 (valid time) coordinate on live reads,
        // matching the 1-D `at` semantics. A pinned read (`as_of` set) is a
        // bitemporal query and bypasses TTL, matching `at_as_of`.
        if as_of.is_none()
            && let (Some(cutoff), Some(&t0)) = (ttl_cutoff(&state, name), ts.first())
            && t0 < cutoff
        {
            return Ok(None);
        }
        // Lazy derived lenses are 1-D (arity 1 here) and evaluate through
        // their expression; every other lens resolves from stored layers.
        if !state.base_types.contains_key(name) {
            return match ts {
                [t] => eval_lens_as_of(&state, name, *t, as_of),
                _ => Err(crate::services::db::arity_error(name, arity, ts.len())),
            };
        }
        Ok(state.db.get(name, ts, as_of))
    }

    /// Point lookup at valid time `t` as of transaction time `as_of`.
    ///
    /// Works for base, materialised and lazy derived lenses: derived
    /// expressions evaluate against leaf data pinned to `as_of`. TTL is
    /// deliberately NOT applied at any level: this is a bitemporal query,
    /// and history (including expired-by-TTL data) must stay queryable as
    /// of any past transaction time. Live reads (`at`, `at_nd` without a
    /// pin, and the range scans without a pin) do apply TTL; this method
    /// and `history` do not.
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
        ensure_lens_exists(&state, name)?;
        ensure_single_axis(&state, name, "at_as_of")?;
        eval_lens_as_of(&state, name, t, Some(as_of))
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

    /// N-dimensional point lookup pinned to one layer id.
    ///
    /// TTL applies to the axis-0 (valid time) coordinate the same way it
    /// applies to `at_layer`.
    pub(crate) fn at_layer_nd(
        &self,
        name: &str,
        ts: &[Timestamp],
        layer_id: u64,
    ) -> Result<Option<Value>, ExecError> {
        let db_arc = self.active_db_arc()?;
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_base_lens(&state, name, "at_layer_nd")?;
        let arity = state.axes.get(name).map_or(1, Vec::len);
        if ts.len() != arity {
            return Err(crate::services::db::arity_error(name, arity, ts.len()));
        }
        if let (Some(cutoff), Some(&t0)) = (ttl_cutoff(&state, name), ts.first())
            && t0 < cutoff
        {
            return Ok(None);
        }
        Ok(state
            .db
            .layers(name)
            .as_deref()
            .and_then(|ls| ls.iter().find(|l| l.id == layer_id))
            .and_then(|l| l.at_nd(ts))
            .cloned())
    }

    /// Per-layer metadata for `HISTORY`, optionally filtered to layers
    /// overlapping `range`.
    ///
    /// Only lenses with stored layers (base and materialised) have a
    /// history; a lazy derived lens stores nothing and is rejected rather
    /// than silently reporting an empty history.
    ///
    /// TTL is deliberately NOT applied: bitemporal history must remain fully
    /// queryable, including layers whose valid time has expired by TTL. The
    /// live point lookups (`at`, `at_nd`, `at_layer`) and live range scans
    /// (`range`, `range_nd`, `reduce`) do apply TTL; pinned (`as_of`) reads
    /// and this method do not.
    pub(crate) fn history(
        &self,
        name: &str,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<Vec<LayerInfo>, ExecError> {
        let db_arc = self.active_db_arc()?;
        if let Some(fast) = fast_serve_arc(&db_arc, name) {
            return Ok(fast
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
                .collect());
        }
        ensure_schemas_replayed(&db_arc);
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_base_lens(&state, name, "history")?;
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
        params: RangeParams<'_>,
    ) -> Result<Vec<(Timestamp, Timestamp, Value)>, ExecError> {
        let RangeParams {
            filter,
            limit,
            offset,
            as_of,
        } = params;
        if start >= end {
            return Err(ExecError::InvalidRange);
        }
        let db_arc = self.active_db_arc()?;
        if filter.is_none()
            && let Some(fast) = fast_serve_arc(&db_arc, name)
            && fast.arity == 1
        {
            let out = fast.db.scan(name, start, end, &[], as_of);
            return Ok(apply_offset_limit(out, offset, limit));
        }
        ensure_schemas_replayed(&db_arc);
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_lens_exists(&state, name)?;
        ensure_single_axis(&state, name, "range")?;
        // TTL clamps live scans only; a pinned scan is a bitemporal query.
        let effective_start = if as_of.is_some() {
            start
        } else {
            ttl_cutoff(&state, name).map_or(start, |c| start.max(c))
        };
        if effective_start >= end {
            return Ok(vec![]);
        }
        if filter.is_none() && state.base_types.contains_key(name) {
            let out = state.db.scan(name, effective_start, end, &[], as_of);
            return Ok(apply_offset_limit(out, offset, limit));
        }
        let (bounds, layers_snap) =
            collect_range_bounds(&state, name, effective_start, end, filter)?;
        let out = match as_of {
            Some(a) => build_range_segments_as_of(&state, name, &bounds, filter, a)?,
            None => build_range_segments(&state, name, &bounds, layers_snap.as_deref(), filter)?,
        };
        Ok(apply_offset_limit(out, offset, limit))
    }

    pub(crate) fn range_nd(
        &self,
        name: &str,
        start: Timestamp,
        end: Timestamp,
        fixed: &[Timestamp],
        as_of: Option<i64>,
    ) -> Result<Vec<(Timestamp, Timestamp, Value)>, ExecError> {
        if start >= end {
            return Err(ExecError::InvalidRange);
        }
        let db_arc = self.active_db_arc()?;
        if let Some(fast) = fast_serve_arc(&db_arc, name)
            && fast.arity == fixed.len().saturating_add(1)
        {
            return Ok(fast.db.scan(name, start, end, fixed, as_of));
        }
        ensure_schemas_replayed(&db_arc);
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_base_lens(&state, name, "range_nd")?;
        let arity = state.axes.get(name).map_or(1, Vec::len);
        let supplied = fixed.len().saturating_add(1);
        if supplied != arity {
            return Err(crate::services::db::arity_error(name, arity, supplied));
        }
        // TTL applies to the axis-0 (valid time) scan window on live reads,
        // matching the 1-D `range` semantics: the effective start never
        // precedes the cutoff. A pinned scan bypasses TTL.
        let effective_start = if as_of.is_some() {
            start
        } else {
            ttl_cutoff(&state, name).map_or(start, |c| start.max(c))
        };
        if effective_start >= end {
            return Ok(vec![]);
        }
        Ok(state.db.scan(name, effective_start, end, fixed, as_of))
    }

    pub(crate) fn reduce(
        &self,
        name: &str,
        start: Timestamp,
        end: Timestamp,
        func: AggFunc,
        as_of: Option<i64>,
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
        let effective_start = if as_of.is_some() {
            start
        } else {
            ttl_cutoff(&state, name).map_or(start, |c| start.max(c))
        };
        if effective_start >= end {
            return Ok(None);
        }
        eval_agg_as_of(&state, name, func, effective_start, end, as_of)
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

    /// Summary info for one lens in the active database.
    ///
    /// Statistics are computed over the resolved segments of the live
    /// view (TTL applied) or of the `as_of` pin (TTL bypassed). The scan
    /// covers the full time axis, so this costs one range scan; a derived
    /// lens whose expression errors over its domain fails the query.
    pub(crate) fn lens_info(&self, name: &str, as_of: Option<i64>) -> Result<LensInfo, ExecError> {
        let db_arc = self.active_db_arc()?;
        ensure_schemas_replayed(&db_arc);
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lens_info_in_state(&state, name, as_of)
    }

    /// Summary info for the named database, active or not.
    pub(crate) fn database_info(&self, name: &str) -> Result<DatabaseInfo, ExecError> {
        let db_arc = {
            let reg = self
                .registry
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let arc = reg
                .databases
                .get(name)
                .cloned()
                .ok_or_else(|| ExecError::UnknownDatabase(name.to_string()))?;
            let active = reg.active.as_deref() == Some(name);
            (arc, active)
        };
        database_info_in_arc(&db_arc.0, name, db_arc.1)
    }

    /// Summary info for every database, sorted by database name. Each
    /// database lists its lenses sorted by lens name.
    pub(crate) fn info(&self) -> Result<Vec<DatabaseInfo>, ExecError> {
        let snapshot: Vec<(String, Arc<RwLock<DbState>>, bool)> = {
            let reg = self
                .registry
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut names: Vec<&String> = reg.databases.keys().collect();
            names.sort();
            names
                .into_iter()
                .filter_map(|name| {
                    reg.databases.get(name).map(|arc| {
                        (
                            name.clone(),
                            arc.clone(),
                            reg.active.as_deref() == Some(name.as_str()),
                        )
                    })
                })
                .collect()
        };
        let mut out = Vec::with_capacity(snapshot.len());
        for (name, db_arc, active) in &snapshot {
            out.push(database_info_in_arc(db_arc, name, *active)?);
        }
        Ok(out)
    }

    pub(crate) fn lenses(&self) -> Result<Vec<String>, ExecError> {
        let db_arc = self.active_db_arc()?;
        ensure_schemas_replayed(&db_arc);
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
    use crate::expr::{BinOp, Expr, Type};
    use crate::services::db::ExecError;
    use crate::value::Value;

    #[test]
    fn ttl_hides_pre_cutoff_nd_data_but_history_keeps_it() {
        let engine = Tau::in_memory();
        // now_secs() == 2000; a 10 s TTL puts the cutoff at valid time 1990.
        engine.clock().set_fixed_now_ms(2_000_000);
        // The nd accessors must honor TTL on the axis-0 coordinate too.
        let x = engine.create_lens("x", Type::Int).unwrap();
        x.append_batch(vec![(0, 100, Value::Int(1)), (2_500, 2_600, Value::Int(2))])
            .unwrap();
        x.set_ttl(10).unwrap();

        // at_nd hides the pre-cutoff interval, shows the post-cutoff one.
        assert_eq!(x.at_nd(&[50], None).unwrap(), None);
        assert_eq!(x.at_nd(&[2_550], None).unwrap(), Some(Value::Int(2)));

        // range_nd over the pre-cutoff window is empty; the cutoff clamps
        // the effective start.
        assert!(x.range_nd(0, 100, &[], None).unwrap().is_empty());
        assert_eq!(
            x.range_nd(1_000, 2_600, &[], None).unwrap(),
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

    #[test]
    fn derived_at_as_of_uses_past_leaf_state_and_nesting() {
        let engine = Tau::in_memory();
        let src = engine.create_lens("src", Type::Int).unwrap();
        engine.clock().set_fixed_now_ms(1_000);
        src.append(0, 100, 10).unwrap();
        let double = engine.derive("double", src.expr() * 2i64, None).unwrap();
        let quad = engine
            .derive("quad", engine.lens("double").expr() * 2i64, None)
            .unwrap();
        engine.clock().set_fixed_now_ms(2_000);
        src.append(0, 100, 20).unwrap();

        assert_eq!(double.at(50).unwrap(), Some(Value::Int(40)));
        assert_eq!(double.at_as_of(50, 1_500).unwrap(), Some(Value::Int(20)));
        assert_eq!(double.at_as_of(50, 999).unwrap(), None);
        assert_eq!(
            double.at_nd(&[50], Some(1_500)).unwrap(),
            Some(Value::Int(20))
        );
        assert_eq!(quad.at_as_of(50, 1_500).unwrap(), Some(Value::Int(40)));
        assert_eq!(quad.at_as_of(50, 2_500).unwrap(), Some(Value::Int(80)));
    }

    #[test]
    fn derived_at_as_of_respects_over_domain() {
        let engine = Tau::in_memory();
        let src = engine.create_lens("src", Type::Int).unwrap();
        engine.clock().set_fixed_now_ms(1_000);
        src.append(0, 100, 3).unwrap();
        let windowed = engine
            .derive("windowed", src.expr() * 2i64, Some((10, 20)))
            .unwrap();

        assert_eq!(windowed.at_as_of(5, 1_500).unwrap(), None);
        assert_eq!(windowed.at_as_of(15, 1_500).unwrap(), Some(Value::Int(6)));
        assert_eq!(windowed.at_as_of(25, 1_500).unwrap(), None);
    }

    #[test]
    fn materialised_at_as_of_uses_refresh_layers() {
        let engine = Tau::in_memory();
        let src = engine.create_lens("src", Type::Int).unwrap();
        engine.clock().set_fixed_now_ms(1_000);
        src.append(0, 100, 10).unwrap();
        let eager = engine
            .xderive("eager", src.expr() * 2i64, Some((0, 100)))
            .unwrap();
        engine.clock().set_fixed_now_ms(2_000);
        src.append(0, 100, 20).unwrap();

        assert_eq!(eager.at(50).unwrap(), Some(Value::Int(40)));
        assert_eq!(eager.at_as_of(50, 1_500).unwrap(), Some(Value::Int(20)));
        assert_eq!(eager.at_as_of(50, 999).unwrap(), None);
    }

    #[test]
    fn derived_at_as_of_rolling_count_uses_past_bounds() {
        let engine = Tau::in_memory();
        let src = engine.create_lens("src", Type::Int).unwrap();
        engine.clock().set_fixed_now_ms(1_000);
        src.append_batch(vec![(0, 50, Value::Int(1)), (50, 100, Value::Int(3))])
            .unwrap();
        let cnt = engine.derive("cnt", src.count_over(-100, 0), None).unwrap();
        engine.clock().set_fixed_now_ms(2_000);
        // A later correction inside (50, 100) must not split the pinned count.
        src.append(60, 70, 9).unwrap();

        assert_eq!(cnt.at(100).unwrap(), Some(Value::Int(4)));
        assert_eq!(cnt.at_as_of(100, 1_500).unwrap(), Some(Value::Int(2)));
    }

    #[test]
    fn range_and_reduce_as_of_pin_base_and_derived() {
        let engine = Tau::in_memory();
        let src = engine.create_lens("src", Type::Int).unwrap();
        engine.clock().set_fixed_now_ms(1_000);
        src.append_batch(vec![(0, 50, Value::Int(1)), (50, 100, Value::Int(3))])
            .unwrap();
        let triple = engine.derive("triple", src.expr() * 3i64, None).unwrap();
        engine.clock().set_fixed_now_ms(2_000);
        src.append(50, 100, 10).unwrap();

        let past = vec![(0, 50, Value::Int(1)), (50, 100, Value::Int(3))];
        assert_eq!(src.range(0, 100).as_of(1_500).collect().unwrap(), past);
        assert_eq!(
            src.range(0, 100).collect().unwrap(),
            vec![(0, 50, Value::Int(1)), (50, 100, Value::Int(10))]
        );
        assert_eq!(
            triple.range(0, 100).as_of(1_500).collect().unwrap(),
            vec![(0, 50, Value::Int(3)), (50, 100, Value::Int(9))]
        );
        let gt2 = Expr::binary(BinOp::Gt, src.expr(), Value::Int(2));
        assert_eq!(
            src.range(0, 100)
                .filter(gt2)
                .as_of(1_500)
                .collect()
                .unwrap(),
            vec![(50, 100, Value::Int(3))]
        );
        assert_eq!(src.sum(0, 100, Some(1_500)).unwrap(), Some(Value::Int(4)));
        assert_eq!(src.sum(0, 100, None).unwrap(), Some(Value::Int(11)));
        assert_eq!(src.max(0, 100, Some(1_500)).unwrap(), Some(Value::Int(3)));
        assert_eq!(
            triple.sum(0, 100, Some(1_500)).unwrap(),
            Some(Value::Int(12))
        );
        assert_eq!(
            triple.count(0, 100, Some(1_500)).unwrap(),
            Some(Value::Int(2))
        );
    }

    #[test]
    fn pinned_reads_bypass_ttl_on_every_path() {
        let engine = Tau::in_memory();
        engine.clock().set_fixed_now_ms(2_000_000);
        let x = engine.create_lens("x", Type::Int).unwrap();
        x.append(0, 100, 1).unwrap();
        x.set_ttl(10).unwrap();

        // Live reads hide the pre-cutoff interval on every path.
        assert_eq!(x.at(50).unwrap(), None);
        assert_eq!(x.at_nd(&[50], None).unwrap(), None);
        assert!(x.range(0, 100).collect().unwrap().is_empty());
        assert!(x.range_nd(0, 100, &[], None).unwrap().is_empty());

        // Pinned reads bypass TTL consistently, `at` and `at_nd` alike.
        assert_eq!(x.at_as_of(50, 3_000_000).unwrap(), Some(Value::Int(1)));
        assert_eq!(
            x.at_nd(&[50], Some(3_000_000)).unwrap(),
            Some(Value::Int(1))
        );
        assert_eq!(
            x.range(0, 100).as_of(3_000_000).collect().unwrap(),
            vec![(0, 100, Value::Int(1))]
        );
        assert_eq!(
            x.range_nd(0, 100, &[], Some(3_000_000)).unwrap(),
            vec![(0, 100, Value::Int(1))]
        );
        assert_eq!(x.sum(0, 100, Some(3_000_000)).unwrap(), Some(Value::Int(1)));
    }

    #[test]
    fn ttl_on_intermediate_derived_applies_live_but_not_pinned() {
        let engine = Tau::in_memory();
        engine.clock().set_fixed_now_ms(2_000_000);
        let a = engine.create_lens("a", Type::Int).unwrap();
        a.append(0, 100, 2).unwrap();
        let mid = engine.derive("mid", a.expr() * 3i64, None).unwrap();
        let outer = engine
            .derive("outer", engine.lens("mid").expr() * 2i64, None)
            .unwrap();
        mid.set_ttl(10).unwrap();

        assert_eq!(a.at(50).unwrap(), Some(Value::Int(2)));
        assert_eq!(mid.at(50).unwrap(), None);
        assert_eq!(outer.at(50).unwrap(), None);
        assert_eq!(mid.at_as_of(50, 3_000_000).unwrap(), Some(Value::Int(6)));
        assert_eq!(outer.at_as_of(50, 3_000_000).unwrap(), Some(Value::Int(12)));
    }

    #[test]
    fn nd_ttl_uses_axis0_and_pins_bypass_it() {
        let engine = Tau::in_memory();
        engine.clock().set_fixed_now_ms(1_000);
        let grid = engine
            .create_lens_nd("grid", Type::Int, &["time", "device"])
            .unwrap();
        grid.append_nd(vec![(vec![(0, 10), (0, 1)], Value::Int(5))])
            .unwrap();
        let layer_id = grid.history(None).unwrap().first().unwrap().id;

        engine.clock().set_fixed_now_ms(100_000);
        grid.set_ttl(10).unwrap();

        assert_eq!(grid.at_nd(&[5, 0], None).unwrap(), None);
        assert_eq!(
            grid.at_nd(&[5, 0], Some(50_000)).unwrap(),
            Some(Value::Int(5))
        );
        assert!(grid.range_nd(0, 10, &[0], None).unwrap().is_empty());
        assert_eq!(
            grid.range_nd(0, 10, &[0], Some(50_000)).unwrap(),
            vec![(0, 10, Value::Int(5))]
        );
        assert_eq!(grid.at_layer_nd(&[5, 0], layer_id).unwrap(), None);
        assert_eq!(grid.history(None).unwrap().len(), 1);
    }

    #[test]
    fn history_rejects_lazy_derived_but_not_materialised() {
        let engine = Tau::in_memory();
        let src = engine.create_lens("src", Type::Int).unwrap();
        src.append(0, 100, 10).unwrap();
        let lazy = engine.derive("lazy", src.expr() * 2i64, None).unwrap();
        let eager = engine
            .xderive("eager", src.expr() * 2i64, Some((0, 100)))
            .unwrap();

        let err = lazy.history(None).unwrap_err();
        assert!(matches!(err, ExecError::InvalidExpr(_)), "{err:?}");
        assert!(err.to_string().contains("history"), "{err}");
        assert_eq!(eager.history(None).unwrap().len(), 1);
        assert_eq!(src.history(None).unwrap().len(), 1);
    }

    #[test]
    fn at_layer_nd_pins_nd_and_rejects_derived() {
        let engine = Tau::in_memory();
        engine.clock().set_fixed_now_ms(1_000);
        let grid = engine
            .create_lens_nd("grid", Type::Int, &["time", "device"])
            .unwrap();
        grid.append_nd(vec![(vec![(0, 10), (0, 1)], Value::Int(1))])
            .unwrap();
        engine.clock().set_fixed_now_ms(2_000);
        grid.append_nd(vec![(vec![(0, 10), (0, 1)], Value::Int(2))])
            .unwrap();
        let ids: Vec<u64> = grid
            .history(None)
            .unwrap()
            .iter()
            .map(|info| info.id)
            .collect();
        assert_eq!(ids.len(), 2);
        assert_eq!(
            grid.at_layer_nd(&[5, 0], ids[0]).unwrap(),
            Some(Value::Int(1))
        );
        assert_eq!(
            grid.at_layer_nd(&[5, 0], ids[1]).unwrap(),
            Some(Value::Int(2))
        );
        assert!(matches!(
            grid.at_layer_nd(&[5], ids[0]).unwrap_err(),
            ExecError::InvalidExpr(_)
        ));

        let src = engine.create_lens("src", Type::Int).unwrap();
        src.append(0, 100, 1).unwrap();
        let derived = engine.derive("derived", src.expr() * 2i64, None).unwrap();
        let err = derived.at_layer_nd(&[50], ids[0]).unwrap_err();
        assert!(matches!(err, ExecError::InvalidExpr(_)), "{err:?}");
        assert!(err.to_string().contains("base"), "{err}");
    }
}
