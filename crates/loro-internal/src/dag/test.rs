#![allow(unused)]
use arbitrary::Arbitrary;
use imbl::HashSet;
use loro_common::HasCounter;
use std::{cmp::Ordering, sync::Arc};

use super::*;
use crate::{
    array_mut_ref,
    change::Lamport,
    id::{Counter, PeerID, ID},
    span::HasIdSpan,
};

#[derive(Debug, PartialEq, Eq, Clone)]
struct TestNode {
    id: ID,
    lamport: Lamport,
    len: usize,
    deps: Arc<Frontiers>,
}

impl TestNode {
    fn new(id: ID, lamport: Lamport, deps: Frontiers, len: usize) -> Self {
        Self {
            id,
            lamport,
            deps: Arc::new(deps),
            len,
        }
    }
}

impl DagNode for TestNode {
    fn deps(&self) -> &Frontiers {
        &self.deps
    }
}

impl Sliceable for TestNode {
    fn slice(&self, from: usize, to: usize) -> Self {
        Self {
            id: self.id.inc(from as Counter),
            lamport: self.lamport + from as Lamport,
            len: to - from,
            deps: if from > 0 {
                Arc::new(self.id.inc(from as Counter - 1).into())
            } else {
                self.deps.clone()
            },
        }
    }
}

impl HasLamport for TestNode {
    fn lamport(&self) -> Lamport {
        self.lamport
    }
}

impl HasId for TestNode {
    fn id_start(&self) -> ID {
        self.id
    }
}

impl HasCounter for TestNode {
    fn ctr_start(&self) -> Counter {
        self.id.counter
    }
}

impl HasLength for TestNode {
    fn content_len(&self) -> usize {
        self.len
    }
}

#[derive(Debug, PartialEq, Eq)]
struct TestDag {
    nodes: FxHashMap<PeerID, Vec<TestNode>>,
    frontier: Frontiers,
    version_vec: VersionVector,
    next_lamport: Lamport,
    client_id: PeerID,
}

impl Dag for TestDag {
    type Node = TestNode;

    fn get(&self, id: ID) -> Option<Self::Node> {
        let arr = self.nodes.get(&id.peer)?;
        arr.binary_search_by(|node| {
            if node.id.counter > id.counter {
                Ordering::Greater
            } else if node.id.counter + node.len as i32 <= id.counter {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        })
        .map_or(None, |x| Some(arr[x].clone()))
    }

    fn frontier(&self) -> &Frontiers {
        &self.frontier
    }

    fn vv(&self) -> &VersionVector {
        &self.version_vec
    }

    fn contains(&self, id: ID) -> bool {
        self.version_vec.includes_id(id)
    }
}

impl TestDag {
    pub fn new(client_id: PeerID) -> Self {
        Self {
            nodes: FxHashMap::default(),
            frontier: Frontiers::new(),
            version_vec: VersionVector::new(),
            next_lamport: 0,
            client_id,
        }
    }

    fn get_last_node(&mut self) -> &mut TestNode {
        self.nodes
            .get_mut(&self.client_id)
            .unwrap()
            .last_mut()
            .unwrap()
    }

    fn push(&mut self, len: usize) {
        let client_id = self.client_id;
        let counter = self.version_vec.entry(client_id).or_insert(0);
        let id = ID::new(client_id, *counter);
        *counter += len as Counter;
        let deps = std::mem::replace(&mut self.frontier, id.inc(len as Counter - 1).into());
        self.nodes.entry(client_id).or_default().push(TestNode::new(
            id,
            self.next_lamport,
            deps,
            len,
        ));
        self.next_lamport += len as u32;
    }

    fn merge(&mut self, other: &TestDag) {
        let mut pending = Vec::new();
        for (_, nodes) in other.nodes.iter() {
            for (i, node) in nodes.iter().enumerate() {
                if self._try_push_node(node, &mut pending, i) {
                    break;
                }
            }
        }

        let mut current = pending;
        let mut pending = Vec::new();
        while !pending.is_empty() || !current.is_empty() {
            if current.is_empty() {
                std::mem::swap(&mut pending, &mut current);
            }

            let (client_id, index) = current.pop().unwrap();
            let node_vec = other.nodes.get(&client_id).unwrap();
            #[allow(clippy::needless_range_loop)]
            for i in index..node_vec.len() {
                let node = &node_vec[i];
                if self._try_push_node(node, &mut pending, i) {
                    break;
                }
            }
        }
    }

    fn update_frontier(frontier: &mut Frontiers, new_node_id: ID, new_node_deps: &Frontiers) {
        frontier.retain(|x| {
            if x.peer == new_node_id.peer && x.counter <= new_node_id.counter {
                return false;
            }

            !new_node_deps
                .iter()
                .any(|y| y.peer == x.peer && y.counter >= x.counter)
        });

        // nodes from the same client with `counter < new_node_id.counter`
        // are filtered out from frontier.
        if frontier.iter().all(|x| x.peer != new_node_id.peer) {
            frontier.push(new_node_id);
        }
    }

    fn _try_push_node(
        &mut self,
        node: &TestNode,
        pending: &mut Vec<(PeerID, usize)>,
        i: usize,
    ) -> bool {
        let client_id = node.id.peer;
        if self.contains(node.id_last()) {
            return false;
        }
        if node.deps.iter().any(|dep| !self.contains(dep)) {
            pending.push((client_id, i));
            return true;
        }
        Self::update_frontier(&mut self.frontier, node.id_last(), &node.deps);
        let contains_start = self.contains(node.id_start());
        let arr = self.nodes.entry(client_id).or_default();
        if contains_start {
            arr.pop();
            arr.push(node.clone());
        } else {
            arr.push(node.clone());
        }
        self.version_vec.set_end(node.id_end());
        self.next_lamport = self.next_lamport.max(node.lamport + node.len as u32);
        false
    }
}

/// ```mermaid /// flowchart RL
/// subgraph client0
/// 0-1("c0: [1, 3)") --> 0-0("c0: [0, 1)")
/// end
///
/// subgraph client1
/// 1-0("c1: [0, 2)")
/// end
///
/// 0-1 --> 1-0
/// ```
#[test]
fn test_dag() {
    let mut a = TestDag::new(0);
    let mut b = TestDag::new(1);
    a.push(1);
    assert_eq!(a.frontier().len(), 1);
    assert_eq!(a.frontier().as_single().unwrap().counter, 0);
    b.push(1);
    a.merge(&b);
    assert_eq!(a.frontier().len(), 2);
    a.push(1);
    assert_eq!(a.frontier().len(), 1);
    // a:   0 --(merge)--- 1
    //            ↑
    //            |
    // b:   0 ----
    assert_eq!(
        a.frontier().iter().next().unwrap(),
        ID {
            peer: 0,
            counter: 1
        }
    );

    // a:   0 --(merge)--- 1 --- 2 -------
    //            ↑                      |
    //            |                     ↓
    // b:   0 ------------1----------(merge)
    a.push(1);
    b.push(1);
    b.merge(&a);
    assert_eq!(b.next_lamport, 3);
    assert_eq!(b.frontier().len(), 2);
    // println!("{}", b.mermaid());
    assert_eq!(
        b.find_replay_base(&[ID::new(0, 2)].into(), &[ID::new(1, 1)].into())
            .0
            .len(),
        0
    );
}

#[derive(Debug, Clone, Copy, Arbitrary)]
pub struct Interaction {
    dag_idx: usize,
    merge_with: Option<usize>,
    len: usize,
}

impl Interaction {
    fn generate(rng: &mut impl rand::Rng, num: usize) -> Self {
        if rng.gen_bool(0.5) {
            let dag_idx = rng.gen_range(0..num);
            let merge_with = (rng.gen_range(1..num - 1) + dag_idx) % num;
            Self {
                dag_idx,
                merge_with: Some(merge_with),
                len: rng.gen_range(1..10),
            }
        } else {
            Self {
                dag_idx: rng.gen_range(0..num),
                merge_with: None,
                len: rng.gen_range(1..10),
            }
        }
    }

    fn apply(&self, dags: &mut [TestDag]) {
        if let Some(merge_with) = self.merge_with {
            if merge_with != self.dag_idx {
                let (from, to) = array_mut_ref!(dags, [self.dag_idx, merge_with]);
                from.merge(to);
            }
        }

        dags[self.dag_idx].push(self.len);
    }
}

// prop_compose! {
//     fn gen_interaction(num: usize) (
//             dag_idx in 0..num,
//             merge_with in 0..num,
//             length in 1..10,
//             should_merge in 0..2
//         ) -> Interaction {
//         Interaction {
//             dag_idx,
//             merge_with: if should_merge == 1 && merge_with != dag_idx { Some(merge_with) } else { None },
//             len: length as usize,
//         }
//     }
// }

fn preprocess(interactions: &mut [Interaction], num: i32) {
    for interaction in interactions.iter_mut() {
        interaction.dag_idx %= num as usize;
        if let Some(ref mut merge_with) = interaction.merge_with {
            *merge_with %= num as usize;
            if *merge_with == interaction.dag_idx {
                *merge_with = (*merge_with + 1) % num as usize;
            }
        }

        interaction.len = (interaction.len % 128).max(1);
    }
}

mod dfs {
    #[allow(unused)]
    #[allow(dead_code)]
    use super::*;
    use crate::allocation::calc_critical_version_dfs;
    use rand::{rngs::StdRng, SeedableRng};

    #[test]
    fn test_dfs_small() {
        let mut a = TestDag::new(0);
        let mut b = TestDag::new(1);
        let mut c = TestDag::new(2);
        a.push(10);
        b.merge(&a);
        b.push(3);
        c.merge(&b);
        c.push(4);
        a.push(3);
        a.merge(&c);
        a.push(2);
        b.merge(&a);
        assert_eq!(
            calc_critical_version_dfs::<TestNode, TestDag>(
                &b,
                &[ID {
                    peer: 0,
                    counter: 13,
                }]
                .into(),
                &[ID {
                    peer: 0,
                    counter: 9,
                }]
                .into(),
            )
            .len(),
            0
        );
    }

    #[test]
    fn test_dfs_big() {
        let num = 5;
        let mut rng = StdRng::seed_from_u64(100);
        let mut dags = (0..num).map(TestDag::new).collect::<Vec<_>>();
        for _ in 0..100 {
            Interaction::generate(&mut rng, num as usize).apply(&mut dags);
        }
        for i in 1..num {
            let (a, other) = array_mut_ref!(&mut dags, [0, i as usize]);
            a.merge(other);
        }
        let start = dags[0].frontier();
        let ends = [
            ID {
                peer: 3,
                counter: 7,
            },
            ID {
                peer: 4,
                counter: 6,
            },
        ]
        .into();
        assert_eq!(calc_critical_version_dfs(&dags[0], start, &ends).len(), 0);
    }
}

mod bfs {
    use arref::array_mut_ref;
    use loro_common::ID;
    use rand::{rngs::StdRng, SeedableRng};

    use crate::{
        allocation::calc_critical_version,
        dag::{
            test::{TestDag, TestNode},
            Dag, Interaction,
        },
    };

    #[test]
    fn test_bfs_small() {
        let mut a = TestDag::new(0);
        let mut b = TestDag::new(1);
        let mut c = TestDag::new(2);
        a.push(10);
        b.merge(&a);
        b.push(3);
        c.merge(&b);
        c.push(4);
        a.push(3);
        a.merge(&c);
        a.push(2);
        b.merge(&a);
        assert_eq!(
            calc_critical_version::<TestNode, TestDag>(
                &b,
                &[ID {
                    peer: 0,
                    counter: 13,
                }]
                .into(),
            )
            .len(),
            0
        );
    }

    #[test]
    fn test_bfs_big() {
        let num = 5;
        let mut rng = StdRng::seed_from_u64(100);
        let mut dags = (0..num).map(TestDag::new).collect::<Vec<_>>();
        for _ in 0..100 {
            Interaction::generate(&mut rng, num as usize).apply(&mut dags);
        }
        for i in 1..num {
            let (a, other) = array_mut_ref!(&mut dags, [0, i as usize]);
            a.merge(other);
        }
        let start = dags[0].frontier();
        let _ends = [ID {
            peer: 3,
            counter: 7,
        }];
        assert_eq!(calc_critical_version(&dags[0], start).len(), 0);
    }
}

#[test]
fn test_alloc() {
    use rand::thread_rng;
    for _ in 1..10000 {
        let num = 4;
        let mut rng = thread_rng();
        let mut dags = (0..num).map(TestDag::new).collect::<Vec<_>>();
        for _ in 0..20 {
            Interaction::generate(&mut rng, num as usize).apply(&mut dags);
        }
        for i in 1..num {
            let (a, other) = array_mut_ref!(&mut dags, [0, i as usize]);
            a.merge(other);
        }
        let a = &dags[0];
        let start = a.frontier();
        let end = crate::allocation::get_end_list(a, start);
        let critical_version_actual: HashSet<ID> =
            crate::allocation::calc_critical_version(a, start)
                .into_iter()
                .collect();
        let critical_version: HashSet<ID> =
            crate::allocation::calc_critical_version_dfs(a, start, &end)
                .into_iter()
                .collect();
        assert!(critical_version_actual.eq(&critical_version));
    }
}

pub fn fuzz_alloc_tree(num: usize, mut actions: Vec<Interaction>) {
    preprocess(&mut actions, num as i32);
    let mut dags = (0..num as u64).map(TestDag::new).collect::<Vec<_>>();
    for action in actions {
        action.apply(&mut dags);
    }

    for i in 1..num {
        let (a, other) = array_mut_ref!(&mut dags, [0, i]);
        a.merge(other);
    }

    let a = &dags[0];
    let start = a.frontier();
    let end = crate::allocation::get_end_list(a, start);
    let actual: HashSet<ID> = crate::allocation::calc_critical_version(a, start)
        .into_iter()
        .collect();
    let expected: HashSet<ID> = crate::allocation::calc_critical_version_dfs(a, start, &end)
        .into_iter()
        .collect();
    assert!(actual.eq(&expected));
}

#[test]
fn failed_fuzz() {
    fuzz_alloc_tree(
        10,
        vec![Interaction {
            dag_idx: 14685055086129564619,
            merge_with: Some(10),
            len: 777939436809428736,
        }],
    )
}
