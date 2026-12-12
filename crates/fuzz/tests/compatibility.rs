#![allow(deprecated)]
#![allow(unexpected_cfgs)]
use std::sync::Arc;

///
/// This macro creates a series of random operations on various container types
/// within a LoroDoc. It's useful for testing and fuzzing purposes.
///
/// # Parameters
///
/// * `$doc` - A reference to a `loro::LoroDoc` instance.
/// * `$seed` - A `u64` value used to seed the random number generator.
/// * `$len` - A `usize` value specifying the number of random operations to perform.
///
/// # Example
///
/// ```
/// let doc = loro::LoroDoc::new();
/// gen_random_ops!(doc, 12345, 100);
/// ```
#[macro_export]
macro_rules! gen_random_ops {
    ($doc:expr, $seed:expr, $len:expr) => {{
        use rand::rngs::StdRng;
        use rand::seq::SliceRandom;
        use rand::{Rng, SeedableRng};

        let mut rng = StdRng::seed_from_u64($seed);
        let containers = ["text", "map", "list", "tree", "movable_list"];

        for _ in 0..$len {
            let container = containers.choose(&mut rng).unwrap();
            match *container {
                "text" => {
                    let text = $doc.get_text("text");
                    let pos = rng.gen_range(0..=text.len_unicode());
                    let content = (0..5).map(|_| rng.gen::<char>()).collect::<String>();
                    if rng.gen_bool(0.7) {
                        text.insert(pos, &content).unwrap_or_default();
                    } else {
                        let del_len = rng.gen_range(0..=text.len_unicode().saturating_sub(pos));
                        text.delete(pos, del_len).unwrap_or_default();
                    }
                }
                "map" => {
                    let map = $doc.get_map("map");
                    let key = format!("key_{}", rng.gen::<u32>());
                    if rng.gen_bool(0.7) {
                        let value = format!("value_{}", rng.gen::<u32>());
                        map.insert(&key, value).unwrap();
                    } else if !map.is_empty() {
                        let v = map.get_value();
                        let existing_key = v
                            .as_map()
                            .unwrap()
                            .keys()
                            .nth(rng.gen_range(0..map.len()))
                            .unwrap();
                        map.delete(&existing_key).unwrap();
                    }
                }
                "list" => {
                    let list = $doc.get_list("list");
                    let pos = rng.gen_range(0..=list.len());
                    if rng.gen_bool(0.7) {
                        let value = rng.gen::<i32>();
                        list.insert(pos, value).unwrap();
                    } else if !list.is_empty() {
                        list.delete(pos, 1).unwrap_or_default();
                    }
                }
                "tree" => {
                    let tree = $doc.get_tree("tree");
                    tree.enable_fractional_index(0);
                    let nodes: Vec<_> = tree.nodes();
                    if nodes.is_empty() {
                        tree.create(None).unwrap();
                    } else {
                        let node = nodes.choose(&mut rng).unwrap();
                        match rng.gen_range(0..3) {
                            0 => {
                                tree.create(Some(*node)).unwrap();
                            }
                            1 if !tree.is_node_deleted(node).unwrap() => {
                                tree.delete(*node).unwrap_or_default();
                            }
                            _ => {
                                if let Some(sibling) = nodes.choose(&mut rng) {
                                    if sibling != node
                                        && !tree.is_node_deleted(sibling).unwrap()
                                        && !tree.is_node_deleted(node).unwrap()
                                    {
                                        tree.mov_before(*node, *sibling).unwrap_or_default();
                                    }
                                }
                            }
                        }
                    }
                }
                "movable_list" => {
                    let movable_list = $doc.get_movable_list("movable_list");
                    let pos = rng.gen_range(0..=movable_list.len());
                    match rng.gen_range(0..3) {
                        0 => {
                            let value = rng.gen::<i32>();
                            movable_list.insert(pos, value).unwrap();
                        }
                        1 => {
                            if !movable_list.is_empty() {
                                movable_list.delete(pos, 1).unwrap_or_default();
                            }
                        }
                        2 => {
                            if !movable_list.is_empty() {
                                let from = rng.gen_range(0..movable_list.len());
                                let to = rng.gen_range(0..=movable_list.len());
                                movable_list.mov(from, to).unwrap_or_default();
                            }
                        }
                        _ => unreachable!("unreachable movable list op"),
                    }
                }
                _ => unreachable!("unreachable container type"),
            }
        }
        $doc.commit();
    }};
}
#[ctor::ctor]
fn init() {
    dev_utils::setup_test_log();
}

mod compatibility_with_10_alpha_4 {
    use super::*;

    trait CompatDoc: Sized {
        fn new_doc() -> Self;
        fn set_peer(&self, peer: u64);
        fn gen_ops(&self, seed: u64, len: usize);
        fn export_shallow_since(&self, peer: u64, counter: i32) -> Vec<u8>;
        fn export_mode_snapshot(&self) -> Vec<u8>;
        fn export_all_updates(&self) -> Vec<u8>;
        fn import_slice(&self, bytes: &[u8]);
        fn deep_json(&self) -> serde_json::Value;
        fn shallow_since_encoded(&self) -> Vec<u8>;
        fn frontiers_encoded(peer: u64, counter: i32) -> Vec<u8>;
        fn export_json_all(&self) -> serde_json::Value;
    }

    macro_rules! impl_compat_doc {
        ($krate:ident $(, $unwrap_json:ident)?) => {
            impl CompatDoc for $krate::LoroDoc {
                fn new_doc() -> Self {
                    Self::new()
                }
                fn set_peer(&self, peer: u64) {
                    self.set_peer_id(peer).unwrap();
                }
                fn gen_ops(&self, seed: u64, len: usize) {
                    gen_random_ops!(self, seed, len);
                }
                fn export_shallow_since(&self, peer: u64, counter: i32) -> Vec<u8> {
                    self.export($krate::ExportMode::shallow_snapshot_since($krate::ID::new(
                        peer, counter,
                    )))
                    .unwrap()
                }
                fn export_mode_snapshot(&self) -> Vec<u8> {
                    self.export($krate::ExportMode::Snapshot).unwrap()
                }
                fn export_all_updates(&self) -> Vec<u8> {
                    self.export($krate::ExportMode::all_updates()).unwrap()
                }
                fn import_slice(&self, bytes: &[u8]) {
                    self.import(bytes).unwrap();
                }
                fn deep_json(&self) -> serde_json::Value {
                    use $krate::ToJson as _;
                    self.get_deep_value().to_json_value()
                }
                fn shallow_since_encoded(&self) -> Vec<u8> {
                    self.shallow_since_frontiers().encode()
                }
                fn frontiers_encoded(peer: u64, counter: i32) -> Vec<u8> {
                    $krate::Frontiers::from_id($krate::ID::new(peer, counter)).encode()
                }
                fn export_json_all(&self) -> serde_json::Value {
                    serde_json::to_value(
                        self.export_json_updates(&Default::default(), &self.oplog_vv())
                            $(.$unwrap_json())?,
                    )
                    .unwrap()
                }
            }
        };
    }

    impl_compat_doc!(loro, unwrap);
    impl_compat_doc!(loro_alpha_4);

    fn assert_deep_eq<A: CompatDoc, B: CompatDoc>(a: &A, b: &B) {
        assert_eq!(a.deep_json(), b.deep_json());
    }

    fn run_shallow_snapshot_pair<A: CompatDoc, B: CompatDoc>(seed: u64) {
        let doc1 = A::new_doc();
        doc1.set_peer(1);
        doc1.gen_ops(seed, 100);
        let snapshot = doc1.export_shallow_since(1, 50);

        let doc2 = B::new_doc();
        doc2.import_slice(&snapshot);
        assert_deep_eq(&doc1, &doc2);
        assert_eq!(doc2.shallow_since_encoded(), A::frontiers_encoded(1, 50));

        doc2.gen_ops(seed, 100);
        let updates = doc2.export_all_updates();
        doc1.import_slice(&updates);
        assert_deep_eq(&doc1, &doc2);
    }

    #[test]
    fn test_shallow_snapshot() {
        run_shallow_snapshot_pair::<loro::LoroDoc, loro_alpha_4::LoroDoc>(12345);
    }

    #[test]
    fn test_shallow_snapshot_mirrored() {
        run_shallow_snapshot_pair::<loro_alpha_4::LoroDoc, loro::LoroDoc>(1234);
    }

    #[test]
    fn test_snapshot() {
        let doc1 = loro_alpha_4::LoroDoc::new_doc();
        doc1.set_peer(1);
        doc1.gen_ops(1234, 100);
        let snapshot = doc1.export_mode_snapshot();

        let doc2 = loro::LoroDoc::new_doc();
        doc2.import_slice(&snapshot);
        assert_deep_eq(&doc1, &doc2);

        doc2.gen_ops(5678, 100);
        let snapshot = doc2.export_mode_snapshot();
        doc1.import_slice(&snapshot);
        assert_deep_eq(&doc1, &doc2);

        assert_eq!(doc1.export_json_all(), doc2.export_json_all());
    }

    #[test]
    fn test_updates() {
        let doc1 = loro_alpha_4::LoroDoc::new_doc();
        let doc2 = Arc::new(loro::LoroDoc::new_doc());
        let doc2_clone = doc2.clone();
        doc1.set_peer(1);
        doc1.subscribe_local_update(Box::new(move |updates| {
            doc2_clone.import(updates).unwrap();
            true
        }))
        .detach();

        for i in 0..5 {
            doc1.gen_ops(i, 10);
            assert_deep_eq(&doc1, doc2.as_ref());
        }
    }

    #[test]
    fn test_update_in_range() {
        let doc1 = loro_alpha_4::LoroDoc::new_doc();
        let doc2 = loro::LoroDoc::new_doc();

        // Generate some initial content
        doc1.gen_ops(1234, 50);
        let version = doc1.oplog_vv();
        let doc1_value = doc1.deep_json();
        doc1.gen_ops(1234, 50);
        let updates = doc1
            .export(loro_alpha_4::ExportMode::updates_till(&version))
            .unwrap();

        doc2.import_slice(&updates);
        assert_eq!(doc1_value, doc2.deep_json());
    }

    #[test]
    fn test_json_updates() {
        let doc1 = loro_alpha_4::LoroDoc::new_doc();
        let doc2 = loro::LoroDoc::new_doc();

        doc1.gen_ops(0, 1000);
        let updates = serde_json::to_string(&doc1.export_json_all()).unwrap();
        doc2.import_json_updates(updates).unwrap();
        assert_deep_eq(&doc1, &doc2);
    }
}
