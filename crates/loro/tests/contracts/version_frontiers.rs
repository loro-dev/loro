use crate::common::peer;
use std::cmp::Ordering;

use loro::{
    ContainerTrait, CounterSpan, ExportMode, Frontiers, ImVersionVector, LoroDoc, VersionRange,
    VersionVector, VersionVectorDiff, ID,
};
use loro_common::{FxHashMap, IdSpanVector};

fn vv(ids: &[ID]) -> VersionVector {
    ids.iter().copied().collect()
}

fn vv_pairs(pairs: &[(u64, i32)]) -> VersionVector {
    pairs.iter().copied().collect()
}

fn span(peer: u64, start: i32, end: i32) -> loro::IdSpan {
    loro::IdSpan::new(peer, start, end)
}

fn span_map(pairs: &[(u64, (i32, i32))]) -> IdSpanVector {
    pairs
        .iter()
        .map(|&(peer, (start, end))| (peer, CounterSpan::new(start, end)))
        .collect()
}

fn sorted_ids(frontiers: &Frontiers) -> Vec<(u64, i32)> {
    let mut ids: Vec<_> = frontiers.iter().map(|id| (id.peer, id.counter)).collect();
    ids.sort();
    ids
}

fn sorted_spans<I>(spans: I) -> Vec<(u64, i32, i32)>
where
    I: IntoIterator<Item = loro::IdSpan>,
{
    let mut spans: Vec<_> = spans
        .into_iter()
        .map(|span| (span.peer, span.counter.start, span.counter.end))
        .collect();
    spans.sort();
    spans
}

fn range_map(pairs: &[(u64, (i32, i32))]) -> FxHashMap<u64, (i32, i32)> {
    pairs.iter().copied().collect()
}

#[test]
fn version_vector_contracts_follow_semantics() -> anyhow::Result<()> {
    let equal = vv_pairs(&[(1, 2), (2, 2)]);
    let greater = vv_pairs(&[(1, 3), (2, 2)]);
    let less = vv_pairs(&[(1, 1), (2, 2)]);
    let incomparable = vv_pairs(&[(1, 4), (2, 1)]);
    let zero_entry = vv_pairs(&[(9, 0)]);

    assert_eq!(equal.partial_cmp(&equal), Some(Ordering::Equal));
    assert_eq!(greater.partial_cmp(&equal), Some(Ordering::Greater));
    assert_eq!(less.partial_cmp(&equal), Some(Ordering::Less));
    assert_eq!(incomparable.partial_cmp(&equal), None);
    assert_eq!(
        zero_entry.partial_cmp(&VersionVector::new()),
        Some(Ordering::Equal)
    );

    let diff_left = vv_pairs(&[(1, 3), (2, 1)]);
    let diff_right = vv_pairs(&[(1, 1), (2, 2)]);
    let diff = diff_left.diff(&diff_right);
    assert_eq!(diff.retreat, span_map(&[(1, (1, 3))]));
    assert_eq!(diff.forward, span_map(&[(2, (1, 2))]));
    assert_eq!(sorted_spans(diff.get_id_spans_left()), vec![(1, 1, 3)]);
    assert_eq!(sorted_spans(diff.get_id_spans_right()), vec![(2, 1, 2)]);

    let mut manual = VersionVectorDiff::default();
    manual.merge_left(span(1, 4, 1));
    manual.merge_left(span(1, 0, 2));
    manual.merge_left(span(3, 2, 4));
    manual.merge_right(span(2, 1, 3));
    manual.merge_right(span(2, 5, 4));
    manual.subtract_start_left(span(1, 0, 3));
    manual.subtract_start_left(span(9, 0, 2));
    manual.subtract_start_right(span(2, 0, 2));
    assert_eq!(manual.retreat, span_map(&[(1, (3, 5)), (3, (2, 4))]));
    assert_eq!(manual.forward, span_map(&[(2, (2, 6))]));

    assert_eq!(
        diff_left.sub_iter(&diff_right).collect::<Vec<_>>(),
        vec![span(1, 1, 3)]
    );
    assert_eq!(
        diff_right.sub_iter(&diff_left).collect::<Vec<_>>(),
        vec![span(2, 1, 2)]
    );
    assert_eq!(
        diff_left
            .sub_iter_im(&diff_right.to_im_vv())
            .collect::<Vec<_>>(),
        vec![span(1, 1, 3)]
    );
    assert_eq!(
        diff_left.iter_between(&diff_right).collect::<Vec<_>>(),
        vec![span(1, 1, 3), span(2, 1, 2)]
    );
    assert_eq!(diff_left.sub_vec(&diff_right), span_map(&[(1, (1, 3))]));
    assert_eq!(diff_left.distance_between(&diff_right), 3);
    assert_eq!(zero_entry.distance_between(&diff_left), 4);
    let negative = vv_pairs(&[(11, i32::MIN)]);
    let negative_small = vv_pairs(&[(11, -1)]);
    let max_counter = vv_pairs(&[(11, i32::MAX)]);
    assert_eq!(negative, VersionVector::new());
    assert_eq!(negative.partial_cmp(&negative_small), Some(Ordering::Equal));
    assert_eq!(
        negative.diff(&VersionVector::new()),
        VersionVectorDiff::default()
    );
    assert_eq!(negative.to_spans(), IdSpanVector::default());
    assert_eq!(
        sorted_spans(max_counter.sub_iter(&negative)),
        vec![(11, 0, i32::MAX)]
    );
    assert_eq!(
        sorted_spans(negative.sub_iter(&VersionVector::new())),
        Vec::<(u64, i32, i32)>::new()
    );
    assert_eq!(
        VersionVector::new().get_missing_span(&negative),
        Vec::<loro::IdSpan>::new()
    );
    assert_eq!(negative.distance_between(&VersionVector::new()), 0);
    assert_eq!(VersionVector::new().distance_between(&negative), 0);
    assert_eq!(negative.distance_between(&max_counter), i32::MAX as usize);
    assert_eq!(VersionRange::from_vv(&negative), VersionRange::new());
    assert_eq!(diff_left.to_spans(), span_map(&[(1, (0, 3)), (2, (0, 1))]));
    assert_eq!(
        diff_left.get_frontiers(),
        Frontiers::from([ID::new(1, 2), ID::new(2, 0)])
    );
    assert!(greater.includes_id(ID::new(1, 2)));
    assert!(!greater.includes_id(ID::new(1, 3)));
    assert!(greater.includes_vv(&greater));
    assert!(greater.includes_vv(&less));
    assert!(!greater.includes_vv(&incomparable));
    assert_eq!(greater.intersection(&less), vv_pairs(&[(1, 1), (2, 2)]));
    assert_eq!(zero_entry.intersection(&greater), VersionVector::new());
    assert_eq!(diff_left.get_missing_span(&diff_right), vec![span(2, 1, 2)]);
    assert_eq!(
        sorted_spans(VersionVector::new().get_missing_span(&diff_left)),
        vec![(1, 0, 3), (2, 0, 1)]
    );

    let mut adjust = VersionVector::new();
    adjust.set_last(ID::new(4, 0));
    assert_eq!(adjust.get_last(4), Some(0));
    assert_eq!(adjust.get(&4), Some(&1));
    assert!(adjust.try_update_last(ID::new(4, 1)));
    assert_eq!(adjust.get(&4), Some(&2));
    assert!(!adjust.try_update_last(ID::new(4, 0)));
    adjust.set_end(ID::new(4, 0));
    assert!(!adjust.contains_key(&4));
    adjust.set_end(ID::new(5, 3));
    assert_eq!(adjust.get(&5), Some(&3));
    adjust.set_end(ID::new(5, 0));
    assert!(!adjust.contains_key(&5));
    assert!(!adjust.try_update_last(ID::new(6, -1)));
    assert!(!adjust.contains_key(&6));
    adjust.set_last(ID::new(6, i32::MAX));
    assert_eq!(adjust.get(&6), Some(&i32::MAX));

    let mut span_ops = vv_pairs(&[(10, 2)]);
    span_ops.extend_to_include_last_id(ID::new(10, 3));
    assert_eq!(span_ops.get(&10), Some(&4));
    span_ops.extend_to_include_end_id(ID::new(10, 6));
    assert_eq!(span_ops.get(&10), Some(&6));
    span_ops.extend_to_include(span(10, 1, 8));
    assert_eq!(span_ops.get(&10), Some(&8));
    span_ops.shrink_to_exclude(span(10, 0, 2));
    assert!(!span_ops.contains_key(&10));

    let mut invalid_spans = VersionVector::new();
    invalid_spans.extend_to_include(span(12, -3, -1));
    assert!(!invalid_spans.contains_key(&12));
    invalid_spans.set_end(ID::new(12, 5));
    invalid_spans.shrink_to_exclude(span(12, -3, -1));
    assert_eq!(invalid_spans.get(&12), Some(&5));
    invalid_spans.shrink_to_exclude(span(12, -3, 2));
    assert!(!invalid_spans.contains_key(&12));

    let mut span_ops = VersionVector::new();
    span_ops.forward(&span_map(&[(7, (1, 3)), (8, (0, 2))]));
    assert_eq!(span_ops, vv_pairs(&[(7, 3), (8, 2)]));
    span_ops.retreat(&span_map(&[(7, (1, 2)), (9, (0, 1))]));
    assert_eq!(span_ops, vv_pairs(&[(7, 1), (8, 2)]));

    let encoded = greater.encode();
    assert_eq!(VersionVector::decode(&encoded)?, greater);
    let mut truncated = encoded.clone();
    truncated.pop();
    assert!(VersionVector::decode(&truncated).is_err());
    assert_eq!(ImVersionVector::decode(&encoded)?, greater.to_im_vv());
    assert!(ImVersionVector::decode(&truncated).is_err());

    let im = greater.to_im_vv();
    assert_eq!(VersionVector::from_im_vv(&im), greater);

    let mut im2 = ImVersionVector::new();
    assert!(im2.is_empty());
    im2.insert(1, 2);
    im2.insert(2, 4);
    assert_eq!(im2.len(), 2);
    assert_eq!(im2.get(&1), Some(&2));
    assert!(im2.contains_key(&2));
    *im2.get_mut(&2).unwrap() = 5;
    assert_eq!(im2.remove(&1), Some(2));
    im2.extend_to_include_vv(greater.iter());
    im2.merge(&im);
    im2.merge_vv(&less);
    im2.extend_to_include_last_id(ID::new(3, 3));
    assert!(im2.contains_key(&3));
    im2.set_last(ID::new(4, 1));
    assert_eq!(im2.to_vv().get(&4), Some(&2));
    im2.set_last(ID::new(4, -1));
    assert!(!im2.contains_key(&4));
    im2.set_last(ID::new(4, i32::MAX));
    assert_eq!(im2.get(&4), Some(&i32::MAX));
    let im_encoded = im2.encode();
    assert_eq!(ImVersionVector::decode(&im_encoded)?, im2);
    im2.clear();
    assert!(im2.is_empty());

    Ok(())
}

#[test]
fn version_range_contracts_follow_semantics() -> anyhow::Result<()> {
    let vv_from_ids = vv(&[ID::new(1, 3), ID::new(2, 2)]);
    let from_vv = VersionRange::from_vv(&vv_from_ids);
    assert_eq!(from_vv.get(&1), Some(&(0, 4)));
    assert_eq!(from_vv.get(&2), Some(&(0, 3)));
    assert!(from_vv.contains_id(ID::new(1, 0)));
    assert!(from_vv.contains_id(ID::new(1, 2)));
    assert!(!from_vv.contains_id(ID::new(1, 4)));
    assert!(from_vv.contains_id_span(span(1, 0, 3)));
    assert!(!from_vv.contains_id_span(span(1, 1, 5)));
    assert!(from_vv.has_overlap_with(span(1, 2, 5)));
    assert!(!from_vv.has_overlap_with(span(3, 0, 1)));

    let a = vv(&[ID::new(1, 2), ID::new(2, 1)]);
    let b = vv(&[ID::new(1, 1), ID::new(2, 2)]);
    let full = VersionRange::from_map(range_map(&[(1, (1, 3)), (2, (1, 3))]));
    assert!(full.contains_ops_between(&a, &b));
    let tight = VersionRange::from_map(range_map(&[(1, (2, 3)), (2, (1, 3))]));
    assert!(!tight.contains_ops_between(&a, &b));

    let mut extend = VersionRange::new();
    assert!(extend.is_empty());
    extend.extends_to_include_id_span(span(3, 4, 1));
    assert_eq!(extend.get(&3), Some(&(2, 5)));
    extend.extends_to_include_id_span(span(3, 0, 6));
    assert_eq!(extend.get(&3), Some(&(0, 6)));
    extend.insert(4, 2, 5);
    assert_eq!(extend.get(&4), Some(&(2, 5)));

    let mut items: Vec<_> = extend
        .iter()
        .map(|(peer, span)| (*peer, span.0, span.1))
        .collect();
    items.sort();
    assert_eq!(items, vec![(3, 0, 6), (4, 2, 5)]);

    extend.iter_mut().for_each(|(_, span)| {
        span.1 += 1;
    });
    assert_eq!(extend.get(&3), Some(&(0, 7)));
    assert_eq!(extend.get(&4), Some(&(2, 6)));
    extend.clear();
    assert!(extend.is_empty());

    Ok(())
}

#[test]
fn frontiers_contracts_follow_semantics() -> anyhow::Result<()> {
    let mut frontiers = Frontiers::new();
    assert!(frontiers.is_empty());
    assert_eq!(frontiers.as_single(), None);
    assert_eq!(frontiers.as_map(), None);

    frontiers.push(ID::new(1, 1));
    assert_eq!(frontiers, Frontiers::from_id(ID::new(1, 1)));
    frontiers.push(ID::new(1, 0));
    assert_eq!(frontiers, Frontiers::from_id(ID::new(1, 1)));
    frontiers.push(ID::new(1, 3));
    assert_eq!(frontiers, Frontiers::from_id(ID::new(1, 3)));
    frontiers.push(ID::new(2, 2));
    assert_eq!(sorted_ids(&frontiers), vec![(1, 3), (2, 2)]);
    assert!(frontiers.as_map().is_some());
    assert!(frontiers.contains(&ID::new(1, 3)));
    assert!(!frontiers.contains(&ID::new(1, 1)));
    assert_eq!(
        sorted_ids(&frontiers),
        sorted_ids(&Frontiers::from(vec![ID::new(1, 3), ID::new(2, 2)]))
    );

    let mut retained = frontiers.clone();
    retained.retain(|id| id.peer == 2);
    assert_eq!(retained, Frontiers::from_id(ID::new(2, 2)));
    retained.retain(|_| false);
    assert!(retained.is_empty());

    let mut removed = frontiers.clone();
    removed.remove(&ID::new(2, 2));
    assert_eq!(removed, Frontiers::from_id(ID::new(1, 3)));
    removed.remove(&ID::new(1, 3));
    assert_eq!(removed, Frontiers::None);

    let mut merged = Frontiers::new();
    merged.merge_with_greater(&frontiers);
    assert_eq!(merged, frontiers);

    let mut same_peer = Frontiers::from_id(ID::new(3, 1));
    same_peer.merge_with_greater(&Frontiers::from_id(ID::new(3, 4)));
    assert_eq!(same_peer, Frontiers::from_id(ID::new(3, 4)));

    let mut diff_peer = Frontiers::from_id(ID::new(3, 4));
    diff_peer.merge_with_greater(&Frontiers::from_id(ID::new(4, 2)));
    assert_eq!(sorted_ids(&diff_peer), vec![(3, 4), (4, 2)]);

    let mut map_merge = Frontiers::from([ID::new(1, 2), ID::new(3, 1)]);
    map_merge.merge_with_greater(&Frontiers::from([ID::new(1, 5), ID::new(2, 4)]));
    assert_eq!(sorted_ids(&map_merge), vec![(1, 5), (2, 4), (3, 1)]);

    let mut keep_one = Frontiers::from([ID::new(1, 1), ID::new(2, 2), ID::new(3, 3)]);
    keep_one.keep_one();
    assert_eq!(keep_one.len(), 1);
    assert!(keep_one.as_single().is_some());

    let deps = Frontiers::from([ID::new(10, 1), ID::new(11, 1)]);
    let mut next = deps.clone();
    next.update_frontiers_on_new_change(ID::new(12, 1), &deps);
    assert_eq!(next, Frontiers::from_id(ID::new(12, 1)));

    let deps = Frontiers::from([ID::new(1, 4), ID::new(4, 4)]);
    let mut next = Frontiers::from([ID::new(1, 4), ID::new(2, 2), ID::new(4, 4)]);
    next.update_frontiers_on_new_change(ID::new(5, 5), &deps);
    assert_eq!(sorted_ids(&next), vec![(2, 2), (5, 5)]);

    let from_option = Frontiers::from(Some(ID::new(7, 1)));
    assert_eq!(from_option, Frontiers::from_id(ID::new(7, 1)));
    assert_eq!(Frontiers::from(None::<ID>), Frontiers::None);
    assert_eq!(
        Frontiers::from([ID::new(8, 2)]),
        Frontiers::from_id(ID::new(8, 2))
    );
    assert_eq!(
        Frontiers::from(vec![ID::new(9, 3)]),
        Frontiers::from_id(ID::new(9, 3))
    );

    let encoded = next.encode();
    assert_eq!(Frontiers::decode(&encoded)?, next);
    let mut truncated = encoded.clone();
    truncated.pop();
    assert!(Frontiers::decode(&truncated).is_err());

    let doc = LoroDoc::new();
    doc.get_map("root").insert("a", 1)?;
    doc.commit();
    let fork = doc.fork();
    fork.get_map("root").insert("b", 2)?;
    fork.commit();
    doc.import(&fork.export(ExportMode::all_updates())?)?;

    let doc_frontiers = doc.oplog_frontiers();
    assert!(!doc_frontiers.is_empty());
    let vv = doc.frontiers_to_vv(&doc_frontiers).unwrap();
    assert_eq!(doc.vv_to_frontiers(&vv), doc_frontiers);
    assert_eq!(doc.vv_to_frontiers(&vv_pairs(&[(77, -1)])), Frontiers::None);
    assert_eq!(
        doc.frontiers_to_vv(&Frontiers::None),
        Some(VersionVector::new())
    );

    let foreign = peer(77);
    foreign.get_text("foreign").insert(0, "x")?;
    foreign.commit();
    assert!(doc.frontiers_to_vv(&foreign.state_frontiers()).is_none());
    assert_eq!(
        doc.minimize_frontiers(&foreign.state_frontiers())
            .expect("foreign frontiers should remain unchanged"),
        foreign.state_frontiers()
    );

    let minimized = doc
        .minimize_frontiers(&doc_frontiers)
        .expect("frontiers from the same doc should be minimizable");
    assert_eq!(doc.frontiers_to_vv(&minimized), Some(vv));
    assert!(minimized.len() <= doc_frontiers.len());

    Ok(())
}

/// A doc with `1@0..=4`, committed as `1@0..=2` and `1@3..=4`.
fn five_ops_of_peer_1() -> LoroDoc {
    let doc = peer(1);
    let text = doc.get_text("t");
    text.insert(0, "abc").unwrap();
    doc.commit();
    text.insert(3, "de").unwrap();
    doc.commit();
    doc
}

#[test]
fn frontiers_keep_the_greatest_id_of_a_peer_in_every_constructor() {
    let ids = vec![ID::new(1, 1), ID::new(1, 3)];
    let expected = Frontiers::from(ID::new(1, 3));
    assert_eq!(Frontiers::from(ids.clone()), expected);
    assert_eq!(Frontiers::from(&ids), expected);
    assert_eq!(Frontiers::from(ids.as_slice()), expected);
    assert_eq!(Frontiers::from([ids[0], ids[1]]), expected);
    assert_eq!(ids.iter().copied().collect::<Frontiers>(), expected);

    let duplicated = Frontiers::from(vec![ID::new(1, 2), ID::new(1, 2)]);
    assert_eq!(duplicated, Frontiers::from(ID::new(1, 2)));
    assert_eq!(duplicated.as_single(), Some(ID::new(1, 2)));
}

/// `checkout` panicked in `Frontiers::eq` and left the doc's locks poisoned.
#[test]
fn checkout_accepts_non_minimal_frontiers_of_one_peer() {
    for frontiers in [
        Frontiers::from(vec![ID::new(1, 1), ID::new(1, 3)]),
        Frontiers::from(vec![ID::new(1, 3), ID::new(1, 3)]),
    ] {
        let doc = five_ops_of_peer_1();
        doc.checkout(&frontiers).unwrap();
        assert_eq!(doc.get_text("t").to_string(), "abcd");
        assert_eq!(doc.state_frontiers(), Frontiers::from(ID::new(1, 3)));

        doc.try_checkout_to_latest().unwrap();
        doc.get_text("t").insert(0, "x").unwrap();
        doc.commit();
        assert_eq!(doc.get_text("t").to_string(), "xabcde");
    }
}

#[test]
fn fork_at_accepts_non_minimal_frontiers_of_one_peer() {
    let doc = five_ops_of_peer_1();
    let fork = doc
        .fork_at(&Frontiers::from(vec![ID::new(1, 1), ID::new(1, 3)]))
        .unwrap();
    assert_eq!(fork.get_text("t").to_string(), "abcd");
    assert_eq!(fork.oplog_frontiers(), Frontiers::from(ID::new(1, 3)));

    doc.get_text("t").insert(0, "x").unwrap();
    doc.commit();
    assert_eq!(doc.get_text("t").to_string(), "xabcde");
}

/// The exported version kept the ancestor ids. With `1@1`, which is not the last op of
/// peer 1 in that version, the bytes could not be imported (loro-dev/loro#1426). With `4@1`
/// they could, and the new doc had `4@1` as a head next to its descendant `0@2`.
#[test]
fn exports_accept_ancestor_ids_of_other_peers_in_frontiers() {
    let doc = five_ops_of_peer_1();
    doc.set_peer_id(2).unwrap();
    doc.get_text("t").insert(5, "f").unwrap();
    doc.commit();
    doc.get_text("t").insert(6, "g").unwrap();
    doc.commit();

    let version = ID::new(2, 0);
    for ancestor in [ID::new(1, 1), ID::new(1, 4)] {
        let frontiers = Frontiers::from([ancestor, version]);

        let fork = doc.fork_at(&frontiers).unwrap();
        assert_eq!(fork.get_text("t").to_string(), "abcdef");
        assert_eq!(fork.oplog_frontiers(), Frontiers::from(version));

        for mode in [
            ExportMode::snapshot_at(&frontiers),
            ExportMode::state_only(Some(&frontiers)),
        ] {
            let imported = LoroDoc::new();
            imported.import(&doc.export(mode).unwrap()).unwrap();
            assert_eq!(imported.get_text("t").to_string(), "abcdef");
            assert_eq!(imported.oplog_frontiers(), Frontiers::from(version));
        }

        // A shallow snapshot retains the tail after the requested cut.
        let shallow = LoroDoc::new();
        let bytes = doc
            .export(ExportMode::shallow_snapshot(&frontiers))
            .unwrap();
        shallow.import(&bytes).unwrap();
        assert_eq!(shallow.shallow_since_frontiers(), Frontiers::from(version));
        assert_eq!(shallow.oplog_frontiers(), doc.oplog_frontiers());
        assert_eq!(shallow.get_deep_value(), doc.get_deep_value());

        assert_eq!(doc.get_text("t").to_string(), "abcdefg");
        assert_still_writable(&doc);
    }
}

#[test]
fn redundant_ancestor_preserves_both_concurrent_heads_at_a_past_version() -> anyhow::Result<()> {
    let doc = five_ops_of_peer_1();
    let seed = doc.oplog_frontiers();
    let other = doc.fork();
    doc.set_peer_id(2)?;
    other.set_peer_id(3)?;
    doc.get_text("t").insert(0, "left")?;
    other.get_text("t").insert(5, "right")?;
    doc.import(&other.export(ExportMode::all_updates())?)?;
    let heads = doc.oplog_frontiers();
    assert_eq!(heads.len(), 2);
    let mut redundant = heads.clone();
    redundant.push(ID::new(1, 1));
    let expected = doc.get_deep_value();
    let version = doc.oplog_vv();

    doc.get_text("t").insert(0, "later")?;
    doc.commit();
    doc.checkout(&seed)?;
    let fork = doc.fork_at(&redundant)?;
    let snapshot = LoroDoc::new();
    snapshot.import(&doc.export(ExportMode::snapshot_at(&redundant))?)?;
    let state = LoroDoc::new();
    state.import(&doc.export(ExportMode::state_only(Some(&redundant)))?)?;
    for copy in [fork, snapshot, state] {
        assert_eq!(copy.get_deep_value(), expected);
        assert_eq!(copy.oplog_vv(), version);
        assert_eq!(copy.oplog_frontiers(), heads);
        assert!(copy.shallow_since_frontiers().len() <= 1);
    }
    assert!(doc.is_detached());
    assert_eq!(doc.state_frontiers(), seed);
    assert_eq!(doc.get_text("t").to_string(), "abcde");
    Ok(())
}

fn assert_still_writable(doc: &LoroDoc) {
    doc.try_attach().unwrap();
    doc.get_map("after").insert("k", 1).unwrap();
    doc.commit();
    doc.export(ExportMode::all_updates()).unwrap();
}

/// A negative counter passed the "is it loaded" check of the lazy dag and was taken
/// for a corrupt change store, under the op log lock.
#[test]
fn negative_counters_in_frontiers_are_not_in_history() {
    let negative = Frontiers::from(ID::new(1, -1));
    let mixed = Frontiers::from(vec![ID::new(1, 1), ID::new(2, -5)]);
    for frontiers in [&negative, &mixed] {
        let doc = five_ops_of_peer_1();
        assert_eq!(doc.frontiers_to_vv(frontiers), None);
        assert_eq!(doc.try_frontiers_to_vv(frontiers).unwrap(), None);
        assert!(doc.cmp_frontiers(frontiers, &Frontiers::new()).is_err());
        assert!(doc.checkout(frontiers).is_err());
        assert!(doc.fork_at(frontiers).is_err());
        assert!(doc.diff(frontiers, &doc.oplog_frontiers()).is_err());
        assert!(doc.revert_to(frontiers).is_err());
        assert_still_writable(&doc);
    }

    let doc = five_ops_of_peer_1();
    assert_eq!(
        doc.minimize_frontiers(&Frontiers::from(vec![ID::new(1, 1), ID::new(1, -5)])),
        Ok(Frontiers::from(ID::new(1, 1)))
    );
    let other = Frontiers::from(vec![ID::new(1, 1), ID::new(2, -5)]);
    assert_eq!(doc.minimize_frontiers(&other), Err(ID::new(2, -5)));
    assert_still_writable(&doc);
}

#[test]
fn vv_to_frontiers_keeps_ids_it_cannot_minimize() {
    let doc = five_ops_of_peer_1();
    let unknown = vv_pairs(&[(1, 3), (9, 1)]);

    assert_eq!(
        sorted_ids(&doc.vv_to_frontiers(&unknown)),
        vec![(1, 2), (9, 0)]
    );
    assert!(matches!(
        doc.try_vv_to_frontiers(&unknown),
        Err(loro::LoroError::FrontiersNotFound(id)) if id == ID::new(9, 0)
    ));
    assert!(doc.checkout(&doc.vv_to_frontiers(&unknown)).is_err());
    assert_still_writable(&doc);
}

#[test]
#[allow(deprecated)] // checks that the deprecated call still panics without poisoning
fn id_spans_of_versions_outside_the_history_are_an_error_that_keeps_the_doc() {
    let doc = five_ops_of_peer_1();
    let latest = doc.oplog_frontiers();
    for unknown in [
        Frontiers::from(ID::new(9, 0)),
        Frontiers::from(ID::new(1, 100)),
        Frontiers::from(vec![ID::new(1, 1), ID::new(9, 0)]),
    ] {
        assert!(doc.try_find_id_spans_between(&unknown, &latest).is_err());
        assert!(doc.try_find_id_spans_between(&latest, &unknown).is_err());

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            doc.find_id_spans_between(&unknown, &latest)
        }));
        assert!(panicked.is_err());
        assert_still_writable(&doc);
    }
}

fn shallow_doc_since_1_at_3() -> LoroDoc {
    let source = five_ops_of_peer_1();
    let doc = LoroDoc::new();
    doc.import(
        &source
            .export(ExportMode::shallow_snapshot(&Frontiers::from(ID::new(
                1, 3,
            ))))
            .unwrap(),
    )
    .unwrap();
    doc
}

#[test]
fn id_spans_from_before_the_shallow_root_are_an_error() {
    let doc = shallow_doc_since_1_at_3();
    let latest = doc.oplog_frontiers();
    for before in [Frontiers::new(), Frontiers::from(ID::new(1, 1))] {
        assert_eq!(
            doc.try_find_id_spans_between(&before, &latest),
            Err(loro::LoroError::SwitchToVersionBeforeShallowRoot)
        );
        assert_eq!(
            doc.try_find_id_spans_between(&latest, &before),
            Err(loro::LoroError::SwitchToVersionBeforeShallowRoot)
        );
        // No distance between a version and itself, wherever it is.
        assert!(doc
            .try_find_id_spans_between(&before, &before)
            .unwrap()
            .forward
            .is_empty());
    }
    assert_still_writable(&doc);
}

#[test]
fn change_lookup_with_a_negative_counter_finds_nothing() {
    for doc in [five_ops_of_peer_1(), shallow_doc_since_1_at_3()] {
        assert!(doc.get_change(ID::new(1, -1)).is_none());
        assert!(doc.try_get_change(ID::new(1, -1)).unwrap().is_none());
    }
}

#[test]
fn updates_from_a_negative_version_start_at_the_beginning() {
    let doc = five_ops_of_peer_1();
    for counter in [-1, i32::MIN] {
        let bytes = doc
            .export(ExportMode::updates(&vv_pairs(&[(1, counter)])))
            .unwrap();
        let copy = LoroDoc::new();
        copy.import(&bytes).unwrap();
        assert_eq!(copy.get_text("t").to_string(), "abcde");
    }
}

#[test]
fn changed_containers_cover_the_part_of_the_range_in_the_doc() {
    for doc in [five_ops_of_peer_1(), shallow_doc_since_1_at_3()] {
        let text = doc.get_text("t").id();
        for (id, len) in [
            (ID::new(1, 3), 100),
            (ID::new(1, 3), usize::MAX),
            (ID::new(1, -1), 100),
        ] {
            assert!(doc.get_changed_containers_in(id, len).contains(&text));
        }
        assert!(doc.get_changed_containers_in(ID::new(1, 100), 1).is_empty());
        assert!(doc.get_changed_containers_in(ID::new(9, 0), 100).is_empty());
        assert_still_writable(&doc);
    }
}
