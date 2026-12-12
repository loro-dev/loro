#![allow(dead_code)]
use crate::{
    dag::{Dag, DagNode},
    id::ID,
    version::Frontiers,
};

use loro_common::FxHashSet;
use std::collections::BinaryHeap;

#[derive(Debug, PartialEq, Eq)]
struct SortBase {
    id: ID,
    lamport: u32,
}

impl PartialOrd for SortBase {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SortBase {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.lamport.cmp(&other.lamport)
    }
}

pub struct BfsBody {
    queue: BinaryHeap<SortBase>,
    visited: FxHashSet<ID>,
}

pub fn calc_critical_version_bfs<T: DagNode, D: Dag<Node = T>>(
    graph: &D,
    start_list: &Frontiers,
) -> Vec<ID> {
    let mut runner = BfsBody::new();
    runner.run(graph, start_list)
}

impl BfsBody {
    fn new() -> Self {
        Self {
            queue: BinaryHeap::new(),
            visited: FxHashSet::default(),
        }
    }

    fn run<T: DagNode, D: Dag<Node = T>>(&mut self, graph: &D, start_list: &Frontiers) -> Vec<ID> {
        let mut start_end_set: FxHashSet<ID> = start_list.iter().collect();
        for start in start_list.iter() {
            self.queue.push(SortBase {
                id: start,
                lamport: graph.get(start).unwrap().lamport(),
            });
        }
        let mut result: Vec<ID> = Vec::new();
        while let Some(SortBase { id, lamport: _ }) = self.queue.pop() {
            if self.queue.is_empty() {
                result.push(id);
            }
            let node = graph.get(id).unwrap();
            if node.deps().is_empty() {
                start_end_set.insert(id);
            } else {
                for to_id in node.deps().iter() {
                    if self.visited.contains(&to_id) {
                        continue;
                    }
                    self.visited.insert(to_id);
                    self.queue.push(SortBase {
                        id: to_id,
                        lamport: graph.get(to_id).unwrap().lamport(),
                    });
                }
            }
        }
        result
            .iter()
            .filter(|id| !start_end_set.contains(id))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dag::mock_dag::{node, TestDag};

    #[test]
    fn sort_base_prioritizes_larger_lamport_in_binary_heap() {
        let mut heap = BinaryHeap::new();
        heap.push(SortBase {
            id: ID::new(1, 0),
            lamport: 10,
        });
        heap.push(SortBase {
            id: ID::new(2, 0),
            lamport: 20,
        });

        assert_eq!(heap.pop().unwrap().id, ID::new(2, 0));
        assert_eq!(heap.pop().unwrap().id, ID::new(1, 0));
    }

    #[test]
    fn bfs_critical_versions_include_linear_cut_points() {
        let root = node(1, 0, 0, Frontiers::default());
        let middle = node(1, 1, 1, root.id.into());
        let head = node(1, 2, 2, middle.id.into());
        let dag = TestDag::new(
            vec![root.clone(), middle.clone(), head.clone()],
            head.id.into(),
        );

        let critical = calc_critical_version_bfs(&dag, &head.id.into());
        assert_eq!(critical, vec![middle.id]);
    }

    #[test]
    fn bfs_critical_versions_skip_start_and_leaf_nodes_in_diamond_graphs() {
        let root = node(1, 0, 0, Frontiers::default());
        let left = node(2, 0, 1, root.id.into());
        let right = node(3, 0, 2, root.id.into());
        let merge = node(4, 0, 3, Frontiers::from([left.id, right.id]));
        let dag = TestDag::new(
            vec![root.clone(), left.clone(), right.clone(), merge.clone()],
            merge.id.into(),
        );

        let critical = calc_critical_version_bfs(&dag, &merge.id.into());
        assert!(critical.is_empty());
    }

    #[test]
    fn dedupes_shared_dependencies_and_filters_terminal_nodes() {
        let head = ID::new(1, 0);
        let graph = TestDag::new(
            vec![
                node(1, 0, 10, Frontiers::from([ID::new(2, 0), ID::new(3, 0)])),
                node(2, 0, 8, ID::new(4, 0).into()),
                node(3, 0, 7, ID::new(4, 0).into()),
                node(4, 0, 1, Frontiers::new()),
            ],
            head.into(),
        );

        let result = calc_critical_version_bfs(&graph, &head.into());

        assert!(result.is_empty());
        assert_eq!(graph.get(ID::new(4, 0)).unwrap().deps().len(), 0);
    }
}
