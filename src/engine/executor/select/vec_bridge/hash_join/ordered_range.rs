//! Slice ordered build buckets before gathering candidate payloads.
//! Keep physical order, including duplicates. Compound predicates always
//! recheck the complete ON condition on every retained pair.
use super::*;
use crate::parser::{boolean::flip_cmp, BinaryOp};

fn bind_columns(
    comparison: (usize, BinaryOp, usize),
    schema: &BatchSchema,
    payload: &vec_hash_join::BuildPayload,
) -> Option<(usize, BinaryOp, usize)> {
    let (a, op, b) = comparison;
    let split = schema.len().checked_sub(payload.columns.len())?;
    if !vec_hash_join::schema_column_uses_i64_lane(schema, a)
        || !vec_hash_join::schema_column_uses_i64_lane(schema, b)
    {
        return None;
    }
    Some(match (a < split, b < split) {
        (true, false) => (a, flip_cmp(op), b - split),
        (false, true) => (b, op, a - split),
        _ => return None,
    })
}

/// The outer hash join still evaluates its original key and residual.
/// This is just a necessary condition on the range join's build rows.
pub(super) struct RangeFilter {
    probe: usize,
    build: usize,
    op: BinaryOp,
    probe_left: bool,
    domain: Arc<crate::engine::executor::select::bloom::ExactIntKeySet>,
}

impl RangeFilter {
    pub(super) fn bind(
        a: usize,
        op: BinaryOp,
        b: usize,
        schema: &BatchSchema,
        split: usize,
        domain: &Arc<crate::engine::executor::select::bloom::ExactIntKeySet>,
    ) -> Option<Self> {
        if !matches!(op, BinaryOp::Add | BinaryOp::Sub)
            || !vec_hash_join::schema_column_uses_i64_lane(schema, a)
            || !vec_hash_join::schema_column_uses_i64_lane(schema, b)
            || (a < split) == (b < split)
        {
            return None;
        }
        Some(Self {
            probe: a.min(b),
            build: a.max(b) - split,
            op,
            probe_left: a < split,
            domain: Arc::clone(domain),
        })
    }

    // Evaluate the inverse in a wider domain. A value outside i64 simply
    // has no preimage. It is never an SQL arithmetic error.
    fn inverse(&self, key: i128, known: i64, known_is_probe: bool) -> i128 {
        match self.op {
            BinaryOp::Add => key - known as i128,
            BinaryOp::Sub if self.probe_left == known_is_probe => known as i128 - key,
            BinaryOp::Sub => key + known as i128,
            _ => unreachable!(),
        }
    }
}

/// Resume a pure INNER theta join at the next physical build row. A large
/// Cartesian fanout never has to fit in the output queue. Only the exact
/// signed comparison is eligible, so NULL pairs have no observable effects.
pub(super) struct RangeProbe {
    batch: Batch,
    rows: Vec<usize>,
    position: usize,
    probe: usize,
    build: usize,
    op: BinaryOp,
    offset: usize,
    candidates: Option<(Vec<u32>, crate::engine::executor::mem_budget::ScopedCharge)>,
    _scratch: crate::engine::executor::mem_budget::ScopedCharge,
}

impl RangeProbe {
    pub(super) fn start(
        program: &expr_batch::BatchExprProgram,
        schema: &BatchSchema,
        payload: &vec_hash_join::BuildPayload,
        batch: &mut Option<Batch>,
    ) -> Option<Self> {
        let (probe, op, build) = bind_columns(program.single_column_range()?, schema, payload)?;
        let data = payload.columns.get(build)?.as_i64_slice()?;
        let input = batch.as_ref()?;
        input.columns().get(probe)?.as_i64_slice()?;
        if data.len() > u32::MAX as usize || input.num_rows() > u32::MAX as usize {
            return None;
        }
        let mut scratch = input.memory_charge();
        let count = input.visible_rows();
        let bytes = count
            .checked_mul(std::mem::size_of::<usize>())?
            .checked_add(DEFAULT_BATCH_ROWS * 2 * std::mem::size_of::<u32>())?;
        if !scratch.add_within(bytes, usize::MAX) {
            return None;
        }
        let mut rows = crate::engine::executor::mem_budget::try_vec_with_capacity(
            count,
            "range probe positions",
        )
        .ok()?;
        rows.extend(input.visible_indices());
        analyze_stats::add_pending_join_runtime(0, count as u64, 0);
        Some(Self {
            batch: batch.take()?,
            position: 0,
            rows,
            probe,
            build,
            op,
            offset: 0,
            candidates: None,
            _scratch: scratch,
        })
    }

    pub(super) fn restrict_candidates(
        &mut self,
        filter: &RangeFilter,
        payload: &vec_hash_join::BuildPayload,
    ) -> Result<(), QueryError> {
        let probe = &self.batch.columns()[filter.probe];
        let build = &payload.columns[filter.build];
        let (Some(p), Some(b)) = (probe.as_i64_slice(), build.as_i64_slice()) else {
            return Ok(());
        };
        let small_probe = self.rows.len() <= b.len();
        let count = self.rows.len().min(b.len());
        let large = self.rows.len().max(b.len());
        let combinations = count.saturating_mul(filter.domain.len());
        // Bound the inverse domain by both the larger input and scratch space.
        if count < 8 || combinations > (large / 2).min(DEFAULT_BATCH_ROWS * 2) {
            return Ok(());
        }
        let mut scratch = self.batch.memory_charge();
        let mut wanted = hashbrown::HashSet::<i64, _>::with_hasher(ahash::RandomState::new());
        // Include control bytes, load factor and power-of-two rounding.
        if scratch.add(combinations * 32 + 64).is_err() || wanted.try_reserve(combinations).is_err()
        {
            return Ok(());
        }

        // Intersect the safe intervals for ALL visible operands. If any
        // pair could overflow, leave qualification and error order intact.
        let (mut lo, mut hi) = (i64::MIN as i128, i64::MAX as i128);
        for index in 0..count {
            let (column, values, row) = if small_probe {
                (probe, p, self.rows[index])
            } else {
                (build, b, index)
            };
            if column.is_null(row) {
                continue;
            }
            let inverse = |key| filter.inverse(key, values[row], small_probe);
            let x = inverse(i64::MIN as i128);
            let y = inverse(i64::MAX as i128);
            lo = lo.max(x.min(y));
            hi = hi.min(x.max(y));
            filter.domain.for_each_key(|key| {
                if let Ok(value) = i64::try_from(inverse(key)) {
                    wanted.insert(value);
                }
            });
        }
        let safe = (lo as i64)..=(hi as i64);
        if !small_probe {
            // Reuse the charged selection, including repeated probe positions.
            for chunk in self.rows.chunks(4096) {
                crate::engine::cancel::check_cancelled()?;
                if chunk.iter().any(|&row| !safe.contains(&p[row])) {
                    return Ok(());
                }
            }
            self.rows
                .retain(|&row| !probe.is_null(row) && wanted.contains(&p[row]));
            return Ok(());
        }

        // Repeated scans of a dense selection are more expensive than the
        // original ordered range search. Stop before publishing any rows.
        let cap = (b.len() / count).min(DEFAULT_BATCH_ROWS);
        let mut selected = Vec::<u32>::new();
        let mut charge = self.batch.memory_charge();
        if charge.add(cap * std::mem::size_of::<u32>()).is_err()
            || selected.try_reserve_exact(cap).is_err()
        {
            return Ok(());
        }
        for (row, &value) in b.iter().enumerate() {
            if row % 4096 == 0 {
                crate::engine::cancel::check_cancelled()?;
            }
            if !safe.contains(&value) {
                return Ok(());
            }
            if wanted.contains(&value) && !build.is_null(row) {
                if selected.len() == cap {
                    return Ok(());
                }
                selected.push(row as u32);
            }
        }
        // Keep physical order and multiplicity. No hash-table iteration
        // influences the order of either input or any LIMIT above us.
        self.candidates = Some((selected, charge));
        Ok(())
    }

    pub(super) fn next(
        &mut self,
        payload: &vec_hash_join::BuildPayload,
        ordered: Option<&OrderedRange>,
        schema: &Arc<BatchSchema>,
    ) -> Result<Option<Batch>, QueryError> {
        let build = &payload.columns[self.build];
        let probe = &self.batch.columns()[self.probe];
        let values = probe.as_i64_slice().expect("bound probe");
        let data = build.as_i64_slice().expect("bound build");
        let mut build_rows = crate::engine::executor::mem_budget::try_vec_with_capacity(
            DEFAULT_BATCH_ROWS,
            "range build rows",
        )?;
        let mut probe_rows = crate::engine::executor::mem_budget::try_vec_with_capacity(
            DEFAULT_BATCH_ROWS,
            "range probe rows",
        )?;
        while let Some(&row) = self.rows.get(self.position) {
            crate::engine::cancel::check_cancelled()?;
            if !probe.is_null(row) {
                let v = values[row];
                if let Some(ordered) = ordered.filter(|_| self.candidates.is_none()) {
                    let mut start = 0;
                    for end in ordered
                        .cuts
                        .iter()
                        .copied()
                        .chain(std::iter::once(data.len()))
                    {
                        if end > self.offset {
                            let range = matching_range(
                                &data[start..end],
                                v,
                                self.op,
                                ordered.descending.expect("constant NLJ bucket"),
                            );
                            let from = (start + range.start).max(self.offset);
                            let to = (start + range.end)
                                .min(from + DEFAULT_BATCH_ROWS - build_rows.len());
                            build_rows.extend(from as u32..to as u32);
                            if build_rows.len() == DEFAULT_BATCH_ROWS {
                                self.offset = to;
                                break;
                            }
                        }
                        start = end;
                    }
                } else {
                    let candidates = self.candidates.as_ref().map(|(rows, _)| rows.as_slice());
                    let end = candidates.map_or(data.len(), <[u32]>::len);
                    while self.offset < end {
                        let i = candidates.map_or(self.offset, |rows| rows[self.offset] as usize);
                        if self.offset % 4096 == 0 {
                            crate::engine::cancel::check_cancelled()?;
                        }
                        self.offset += 1;
                        let hit = match self.op {
                            BinaryOp::Lt => data[i] < v,
                            BinaryOp::LtEq => data[i] <= v,
                            BinaryOp::Gt => data[i] > v,
                            BinaryOp::GtEq => data[i] >= v,
                            _ => unreachable!(),
                        };
                        if hit && !build.is_null(i) {
                            build_rows.push(i as u32);
                            if build_rows.len() == DEFAULT_BATCH_ROWS {
                                break;
                            }
                        }
                    }
                }
                probe_rows.resize(build_rows.len(), row as u32);
                if build_rows.len() == DEFAULT_BATCH_ROWS {
                    break;
                }
            }
            self.position += 1;
            self.offset = 0;
        }
        if build_rows.is_empty() {
            return Ok(None);
        }
        analyze_stats::add_pending_join_runtime(0, 0, build_rows.len() as u64);
        Ok(Some(vec_hash_join::gather_pairs_batch(
            &payload.columns,
            &self.batch,
            &build_rows,
            &probe_rows,
            false,
            schema,
        )))
    }
}

#[derive(Clone)]
pub(super) struct OrderedRange {
    probe: usize,
    build: usize,
    op: BinaryOp,
    descending: Option<bool>,
    // Exclusive boundaries in the contiguous constant-key NLJ bucket.
    cuts: Box<[usize]>,
}

impl OrderedRange {
    pub(super) fn bind(
        program: &expr_batch::BatchExprProgram,
        schema: &BatchSchema,
        payload: &vec_hash_join::BuildPayload,
        build_key: usize,
    ) -> Option<Self> {
        Self::try_bind(program, schema, payload, Some(build_key))
    }

    pub(super) fn bind_grouped(
        program: &expr_batch::BatchExprProgram,
        schema: &BatchSchema,
        payload: &vec_hash_join::BuildPayload,
    ) -> Option<Self> {
        Self::try_bind(program, schema, payload, None)
    }

    fn try_bind(
        program: &expr_batch::BatchExprProgram,
        schema: &BatchSchema,
        payload: &vec_hash_join::BuildPayload,
        build_key: Option<usize>,
    ) -> Option<Self> {
        let (probe, op, build) = bind_columns(program.leading_column_range()?, schema, payload)?;
        let column = payload.columns.get(build)?;
        let data = column.as_i64_slice()?;
        // A null comparison is UNKNOWN, so a later conjunct can still raise
        // a diagnostic. Do not discard any such pairs.
        if column.count_non_null() != data.len() {
            return None;
        }
        let Some(build_key) = build_key else {
            use vec_hash_join::I64BuildIndex;
            // Verify order once per bucket, without rearranging the payload.
            // Different keys can have different directions.
            let ordered = |hits: &[u32]| {
                let values = hits.iter().map(|&i| data[i as usize]);
                values.clone().is_sorted() || values.is_sorted_by(|a, b| a >= b)
            };
            let valid = match payload.i64_index.as_ref()? {
                I64BuildIndex::DenseUnique { .. } => false,
                I64BuildIndex::Hash(map) => map.values().all(|hits| ordered(hits)),
                I64BuildIndex::DenseMulti { offsets, rows, .. } => offsets
                    .windows(2)
                    .all(|w| ordered(&rows[w[0] as usize..w[1] as usize])),
            };
            return valid.then_some(Self {
                probe,
                build,
                op,
                descending: None,
                cuts: Box::default(),
            });
        };
        let key = payload.columns.get(build_key)?.as_i64_slice()?.first()?;
        let hits = payload.i64_index.as_ref()?.get(key)?;
        if hits.len() != data.len() || !hits.iter().copied().eq(0..u32::try_from(data.len()).ok()?)
        {
            return None;
        }
        let (descending, cuts) = if data.is_sorted() {
            (false, Box::default())
        } else if data.is_sorted_by(|a, b| a >= b) {
            (true, Box::default())
        } else {
            // A few monotone runs occur naturally when scanning consecutive
            // input batches. Never sort: a cut only splits the original order.
            let (descending, cuts) = ordered_runs(data)?;
            (descending, cuts)
        };
        Some(Self {
            probe,
            build,
            op,
            descending: Some(descending),
            cuts,
        })
    }

    pub(super) fn cuts(&self) -> &[usize] {
        &self.cuts
    }

    pub(super) fn for_batch<'a>(
        &self,
        columns: &'a [ColumnVector],
        probe: &'a Batch,
    ) -> Option<impl Fn(usize, &[u32]) -> std::ops::Range<usize> + 'a> {
        let build = columns.get(self.build)?.as_i64_slice()?;
        let column = probe.columns().get(self.probe)?;
        let values = column.as_i64_slice()?;
        let (op, descending) = (self.op, self.descending);
        Some(move |row, hits: &[u32]| {
            if column.is_null(row) || hits.is_empty() {
                0..hits.len()
            } else if let Some(desc) = descending {
                let first = hits[0] as usize;
                matching_range(&build[first..first + hits.len()], values[row], op, desc)
            } else {
                let get = |i: &u32| build[*i as usize];
                let desc = get(&hits[0]) > get(hits.last().unwrap());
                matching_indices(hits, values[row], op, desc, get)
            }
        })
    }
}

/// Keep binary search cheaper than scanning small fragments. Cap the
/// retained boundaries even for arbitrarily large, nearly ordered inputs.
fn ordered_runs(data: &[i64]) -> Option<(bool, Box<[usize]>)> {
    const MAX_RUNS: usize = 32;
    let limit = (data.len() / 32).min(MAX_RUNS);
    if limit < 2 {
        return None;
    }
    for desc in [false, true] {
        let mut cuts = smallvec::SmallVec::<[usize; MAX_RUNS]>::new();
        for (i, pair) in data.windows(2).enumerate() {
            let out_of_order = if desc {
                pair[0] < pair[1]
            } else {
                pair[0] > pair[1]
            };
            if out_of_order {
                cuts.push(i + 1);
                if cuts.len() >= limit {
                    break;
                }
            }
        }
        if cuts.len() < limit {
            return Some((desc, cuts.into_vec().into_boxed_slice()));
        }
    }
    None
}

fn matching_range(
    data: &[i64],
    value: i64,
    op: BinaryOp,
    descending: bool,
) -> std::ops::Range<usize> {
    matching_indices(data, value, op, descending, |x| *x)
}

fn matching_indices<T>(
    data: &[T],
    value: i64,
    op: BinaryOp,
    descending: bool,
    get: impl Fn(&T) -> i64,
) -> std::ops::Range<usize> {
    use BinaryOp::*;
    let n = data.len();
    match (op, descending) {
        (Lt, false) => 0..data.partition_point(|x| get(x) < value),
        (LtEq, false) => 0..data.partition_point(|x| get(x) <= value),
        (Gt, false) => data.partition_point(|x| get(x) <= value)..n,
        (GtEq, false) => data.partition_point(|x| get(x) < value)..n,
        (Gt, true) => 0..data.partition_point(|x| get(x) > value),
        (GtEq, true) => 0..data.partition_point(|x| get(x) >= value),
        (Lt, true) => data.partition_point(|x| get(x) >= value)..n,
        (LtEq, true) => data.partition_point(|x| get(x) > value)..n,
        _ => 0..n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_probe_filters_only_safe_sparse_integer_domains() {
        use crate::engine::executor::{
            mem_budget, select::bloom::ExactIntKeySetBuilder, vec::schema::BatchField,
        };
        use crate::types::{ColumnType, Value};
        let field = |name: &str| BatchField {
            table: "t".into(),
            alias: None,
            name: name.into(),
            column_type: ColumnType::LongLong,
            source: Default::default(),
        };
        let schema = Arc::new(BatchSchema::new(vec![field("p"), field("b"), field("k")]));
        let ast = crate::parser::parse_expr_fragment("p <= b").unwrap();
        let program = expr_batch::BatchExprProgram::compile(&ast, &schema)
            .unwrap()
            .unwrap();
        let probe = Batch::new(
            Arc::new(BatchSchema::new(vec![field("p")])),
            vec![ColumnVector::from_values(vec![
                Value::Int(1),
                Value::Null,
                Value::Int(3),
            ])],
        )
        .with_selection(Selection::Indices(vec![2, 0, 1, 0, 2, 0, 2, 0]));

        let build = |fill: i64| {
            let mut data = vec![Value::Int(fill); 128];
            data[..4].clone_from_slice(&[Value::Int(9), Value::Null, Value::Int(7), Value::Int(9)]);
            let schema = Arc::new(BatchSchema::new(vec![field("b"), field("k")]));
            let batch = Batch::new(
                schema.clone(),
                vec![
                    ColumnVector::from_values(data),
                    ColumnVector::I64 {
                        data: vec![1; 128],
                        nulls: None,
                    },
                ],
            );
            let mut source = MaterializedBatchOperator::new(schema, vec![batch]);
            vec_hash_join::collect_build_payload_i64_only(&mut source, &[1], &[false], &[None])
                .unwrap()
        };
        let domain = |keys: &[i64]| {
            let mut set = ExactIntKeySetBuilder::with_capacity(keys.len()).unwrap();
            for &key in keys {
                set.insert(key.into());
            }
            Arc::new(set.finish().unwrap())
        };
        let payload = build(1000);
        let start = |payload: &vec_hash_join::BuildPayload| {
            RangeProbe::start(&program, &schema, payload, &mut Some(probe.clone())).unwrap()
        };
        for (a, op, b, key) in [
            (0, BinaryOp::Add, 1, 10),
            (1, BinaryOp::Add, 0, 10),
            (1, BinaryOp::Sub, 0, 6),
            (0, BinaryOp::Sub, 1, -6),
        ] {
            let filter =
                RangeFilter::bind(a, op, b, &schema, 1, &domain(&[i64::MIN, key, key])).unwrap();
            let mut range = start(&payload);
            range.restrict_candidates(&filter, &payload).unwrap();
            let out = range.next(&payload, None, &schema).unwrap().unwrap();
            let actual: Vec<_> = out
                .visible_indices()
                .map(|row| {
                    (
                        out.columns()[0].value_at(row),
                        out.columns()[1].value_at(row),
                    )
                })
                .collect();
            let expected: Vec<_> = [3, 1, 1, 3, 1, 3, 1]
                .into_iter()
                .flat_map(|p| [9, 7, 9].map(|b| (Value::Int(p), Value::Int(b))))
                .collect();
            assert_eq!(actual, expected);
            assert!(range.next(&payload, None, &schema).unwrap().is_none());
        }

        let filter = RangeFilter::bind(0, BinaryOp::Add, 1, &schema, 1, &domain(&[10])).unwrap();
        for fill in [i64::MAX, 7] {
            let build = build(fill);
            let mut range = start(&build);
            range.restrict_candidates(&filter, &build).unwrap();
            assert!(range.candidates.is_none(), "overflow or dense domain");
        }
        let budget = Arc::new(mem_budget::MemBudget::new(1024 * 1024));
        mem_budget::with_query_budget(Arc::clone(&budget), || {
            let mut range = start(&payload);
            let hold = mem_budget::force_charge_scoped(budget.remaining() - 32).unwrap();
            let before = budget.used();
            range.restrict_candidates(&filter, &payload).unwrap();
            assert!(range.candidates.is_none());
            assert_eq!(budget.used(), before);
            drop((hold, range));
            assert_eq!(budget.used(), 0);
        });
    }

    #[test]
    fn ordered_ranges_preserve_duplicates_and_extremes() {
        use BinaryOp::*;
        let mut data = [i64::MIN, -5, -5, 0, 4, 4, 4, i64::MAX];
        for descending in [false, true] {
            if descending {
                data.reverse();
            }
            for value in [i64::MIN, -7, -5, 0, 1, 4, 5, i64::MAX] {
                for op in [Lt, LtEq, Gt, GtEq] {
                    let range = matching_range(&data, value, op, descending);
                    for (row, &x) in data.iter().enumerate() {
                        assert_eq!(
                            range.contains(&row),
                            match op {
                                Lt => x < value,
                                LtEq => x <= value,
                                Gt => x > value,
                                GtEq => x >= value,
                                _ => unreachable!(),
                            }
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ordered_range_run_cuts_keep_physical_order_and_boundary_duplicates() {
        use BinaryOp::*;
        for reverse in [false, true] {
            let mut data = (0..257).map(|i| i % 64 / 2).collect::<Vec<i64>>();
            if reverse {
                data.reverse();
            }
            let (desc, cuts) = ordered_runs(&data).unwrap();
            assert_eq!(desc, reverse);
            for value in [-1, 0, 1, 14, 31, 32] {
                for op in [Lt, LtEq, Gt, GtEq] {
                    let mut result = Vec::new();
                    let mut start = 0;
                    for end in cuts.iter().copied().chain(std::iter::once(data.len())) {
                        let range = matching_range(&data[start..end], value, op, desc);
                        result.extend(range.map(|offset| start + offset));
                        start = end;
                    }
                    let expected = data
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &x)| {
                            match op {
                                Lt => x < value,
                                LtEq => x <= value,
                                Gt => x > value,
                                GtEq => x >= value,
                                _ => unreachable!(),
                            }
                            .then_some(i)
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(result, expected);
                }
            }
        }
        assert!(ordered_runs(&(0..4096).map(|i| i % 3).collect::<Vec<i64>>()).is_none());
    }

    #[test]
    fn ordered_range_requires_a_leading_comparison_and_one_ordered_bucket() {
        use crate::engine::executor::vec::schema::BatchField;
        use crate::types::{ColumnType, Value};
        let field = |name: &str| BatchField {
            table: "t".into(),
            alias: None,
            name: name.into(),
            column_type: ColumnType::LongLong,
            source: Default::default(),
        };
        let schema = BatchSchema::new(vec![field("p"), field("b"), field("k")]);
        let build = |values: Vec<Value>, keys: Vec<i64>| {
            let schema = Arc::new(BatchSchema::new(vec![field("b"), field("k")]));
            let batch = Batch::new(
                schema.clone(),
                vec![
                    ColumnVector::from_values(values),
                    ColumnVector::I64 {
                        data: keys,
                        nulls: None,
                    },
                ],
            );
            let mut source = MaterializedBatchOperator::new(schema, vec![batch]);
            vec_hash_join::collect_build_payload_i64_only(&mut source, &[1], &[false], &[None])
                .unwrap()
        };
        let bind = |sql: &str, payload: &vec_hash_join::BuildPayload| {
            let ast = crate::parser::parse_expr_fragment(sql).unwrap();
            let program = expr_batch::BatchExprProgram::compile(&ast, &schema)
                .unwrap()
                .unwrap();
            OrderedRange::bind(&program, &schema, payload, 1)
        };
        let values = vec![Value::Int(-3), Value::Int(0), Value::Int(0), Value::Int(8)];
        let payload = build(values.clone(), vec![1; 4]);
        let probe = Batch::new(
            Arc::new(BatchSchema::new(vec![field("p")])),
            vec![ColumnVector::from_values(vec![Value::Int(0), Value::Null])],
        );
        for sql in ["b > p", "p < b AND b*b > 0"] {
            let bound = bind(sql, &payload).expect("range should be enabled");
            let range = bound.for_batch(&payload.columns, &probe).unwrap();
            assert_eq!(range(0, &[0, 1, 2, 3]), 3..4);
            assert_eq!(range(1, &[0, 1, 2, 3]), 0..4);
        }
        for sql in ["p < b OR p = 0", "p*p < b AND p < b", "b < k"] {
            assert!(bind(sql, &payload).is_none());
        }
        let multi = build(values.clone(), vec![1, 2, 1, 2]);
        assert!(bind("b > p", &multi).is_none());
        let ast = crate::parser::parse_expr_fragment("b > p").unwrap();
        let program = expr_batch::BatchExprProgram::compile(&ast, &schema)
            .unwrap()
            .unwrap();
        let grouped = OrderedRange::bind_grouped(&program, &schema, &multi).unwrap();
        let bounds = grouped.for_batch(&multi.columns, &probe).unwrap();
        assert_eq!(bounds(0, &[0, 2]), 2..2);
        assert_eq!(bounds(0, &[1, 3]), 1..2);
        assert_eq!(bounds(1, &[1, 3]), 0..2);
        let mut unsorted = values.clone();
        unsorted.swap(0, 1);
        assert!(bind("b > p", &build(unsorted, vec![1; 4])).is_none());
        let mut nullable = values;
        nullable[2] = Value::Null;
        assert!(bind("b > p", &build(nullable, vec![1; 4])).is_none());
    }

    #[test]
    fn range_probe_resumes_inside_runs_and_keeps_selection_order() {
        use crate::engine::executor::vec::schema::BatchField;
        use crate::types::{ColumnType, Value};
        let field = |name: &str| BatchField {
            table: "t".into(),
            alias: None,
            name: name.into(),
            column_type: ColumnType::LongLong,
            source: Default::default(),
        };
        let schema = Arc::new(BatchSchema::new(vec![field("p"), field("b"), field("k")]));
        let probe = Batch::new(
            Arc::new(BatchSchema::new(vec![field("p")])),
            vec![ColumnVector::from_values(vec![
                Value::Int(10),
                Value::Null,
                Value::Int(15),
            ])],
        )
        .with_selection(Selection::Indices(vec![2, 1, 0, 2]));
        for unordered in [false, true] {
            let n = DEFAULT_BATCH_ROWS * 2 + 17;
            let values = (0..n)
                .map(|row| {
                    if unordered && row % 19 == 0 {
                        None
                    } else {
                        Some((row % (DEFAULT_BATCH_ROWS + 1)) as i64)
                    }
                })
                .collect::<Vec<_>>();
            let build_schema = Arc::new(BatchSchema::new(vec![field("b"), field("k")]));
            let batch = Batch::new(
                build_schema.clone(),
                vec![
                    ColumnVector::from_values(
                        values
                            .iter()
                            .map(|v| v.map_or(Value::Null, Value::Int))
                            .collect(),
                    ),
                    ColumnVector::I64 {
                        data: vec![1; n],
                        nulls: None,
                    },
                ],
            );
            let mut source = MaterializedBatchOperator::new(build_schema, vec![batch]);
            let payload =
                vec_hash_join::collect_build_payload_i64_only(&mut source, &[1], &[false], &[None])
                    .unwrap();
            let compile = |sql| {
                let ast = crate::parser::parse_expr_fragment(sql).unwrap();
                expr_batch::BatchExprProgram::compile(&ast, &schema)
                    .unwrap()
                    .unwrap()
            };
            let mut input = Some(probe.clone());
            assert!(RangeProbe::start(
                &compile("p <= b AND b > 100"),
                &schema,
                &payload,
                &mut input
            )
            .is_none());
            let program = compile("p <= b");
            let order = OrderedRange::bind(&program, &schema, &payload, 1);
            assert_eq!(order.is_none(), unordered);
            let mut kernel = RangeProbe::start(&program, &schema, &payload, &mut input).unwrap();
            let mut expected = [15, 10, 15].into_iter().flat_map(|p| {
                values
                    .iter()
                    .flatten()
                    .filter(move |&&b| p <= b)
                    .map(move |&b| (p, b))
            });
            let mut batches = 0;
            while let Some(result) = kernel.next(&payload, order.as_ref(), &schema).unwrap() {
                assert!(result.num_rows() <= DEFAULT_BATCH_ROWS);
                batches += 1;
                for row in result.visible_indices() {
                    let (p, b) = expected.next().unwrap();
                    assert_eq!(result.columns()[0].value_at(row), Value::Int(p));
                    assert_eq!(result.columns()[1].value_at(row), Value::Int(b));
                }
            }
            assert!(batches > 2 && expected.next().is_none());
        }
    }
}
