use loro_common::FxHashSet;

use crate::{
    dag::{Dag, DagNode},
    id::ID,
    version::Frontiers,
};

fn get_all_points<T: DagNode, D: Dag<Node = T>>(
    graph: &D,
    points: &mut FxHashSet<ID>,
    current: &ID,
) {
    let mut pending = vec![*current];
    while let Some(next) = pending.pop() {
        if points.insert(next) {
            pending.extend(graph.get(next).unwrap().deps().iter());
        }
    }
}

pub fn get_end_list<T: DagNode, D: Dag<Node = T>>(graph: &D, start_list: &Frontiers) -> Frontiers {
    let mut end_set: FxHashSet<ID> = FxHashSet::default();
    let mut visited = FxHashSet::default();
    let mut pending: Vec<_> = start_list.iter().collect();
    while let Some(current) = pending.pop() {
        if !visited.insert(current) {
            continue;
        }
        let node = graph.get(current).unwrap();
        if node.deps().is_empty() {
            end_set.insert(current);
        } else {
            pending.extend(node.deps().iter());
        }
    }
    end_set.into_iter().collect()
}

pub fn calc_critical_version_dfs<T: DagNode, D: Dag<Node = T>>(
    graph: &D,
    start_list: &Frontiers,
    end_list: &Frontiers,
) -> Vec<ID> {
    let mut result: Vec<ID> = vec![];
    let mut points: FxHashSet<ID> = FxHashSet::default();
    let start_list_set: FxHashSet<ID> = FxHashSet::from_iter(start_list.iter());
    let end_list_set: FxHashSet<ID> = FxHashSet::from_iter(end_list.iter());
    for start_id in start_list.iter() {
        get_all_points(graph, &mut points, &start_id);
    }
    for escape in points {
        let mut flag = false;
        for start_id in start_list.iter() {
            if dfs(graph, &start_id, &escape, &end_list_set) {
                flag = true;
                break;
            }
        }
        if flag {
            continue;
        }
        if !end_list_set.contains(&escape) && !start_list_set.contains(&escape) {
            result.push(escape);
        }
    }
    result
}

fn dfs<T: DagNode, D: Dag<Node = T>>(
    graph: &D,
    current: &ID,
    escape: &ID,
    end_list_set: &FxHashSet<ID>,
) -> bool {
    let mut visited = FxHashSet::default();
    let mut pending = vec![*current];
    while let Some(next) = pending.pop() {
        if next == *escape || !visited.insert(next) {
            continue;
        }
        if end_list_set.contains(&next) {
            return true;
        }
        pending.extend(graph.get(next).unwrap().deps().iter());
    }
    false
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::dag::mock_dag::{node, TestDag};

    fn as_set(ids: Vec<ID>) -> HashSet<ID> {
        ids.into_iter().collect()
    }

    fn forked_graph() -> TestDag {
        let head = ID::new(1, 0);
        TestDag::new(
            vec![
                node(1, 0, 10, Frontiers::from([ID::new(2, 0), ID::new(3, 0)])),
                node(2, 0, 7, Frontiers::new()),
                node(3, 0, 8, Frontiers::new()),
            ],
            head.into(),
        )
    }

    #[test]
    fn end_list_collects_dependency_leaves_from_all_start_frontiers() {
        let a = node(1, 0, 0, Frontiers::default());
        let b = node(1, 1, 1, a.id.into());
        let c = node(2, 0, 2, a.id.into());
        let d = node(3, 0, 3, Frontiers::from([b.id, c.id]));
        let e = node(4, 0, 4, c.id.into());
        let dag = TestDag::new(
            vec![a.clone(), b.clone(), c.clone(), d.clone(), e.clone()],
            Frontiers::from([d.id, e.id]),
        );

        let ends = get_end_list(&dag, &Frontiers::from([d.id, e.id]));
        assert_eq!(ends, Frontiers::from(a.id));
    }

    #[test]
    fn dfs_critical_versions_include_linear_cut_points() {
        let root = node(1, 0, 0, Frontiers::default());
        let middle = node(1, 1, 1, root.id.into());
        let head = node(1, 2, 2, middle.id.into());
        let dag = TestDag::new(
            vec![root.clone(), middle.clone(), head.clone()],
            head.id.into(),
        );

        let critical = calc_critical_version_dfs(&dag, &head.id.into(), &root.id.into());
        assert_eq!(critical, vec![middle.id]);
    }

    #[test]
    fn dfs_critical_versions_exclude_diamond_branches_with_alternate_paths() {
        let root = node(1, 0, 0, Frontiers::default());
        let left = node(2, 0, 1, root.id.into());
        let right = node(3, 0, 2, root.id.into());
        let merge = node(4, 0, 3, Frontiers::from([left.id, right.id]));
        let dag = TestDag::new(
            vec![root.clone(), left.clone(), right.clone(), merge.clone()],
            merge.id.into(),
        );

        let critical = calc_critical_version_dfs(&dag, &merge.id.into(), &root.id.into());
        assert!(critical.is_empty());
    }

    #[test]
    fn shared_ancestors_are_read_once_per_traversal() {
        let root = node(1, 0, 0, Frontiers::default());
        let left = node(2, 0, 1, root.id.into());
        let right = node(3, 0, 1, root.id.into());
        let head = node(4, 0, 2, Frontiers::from([left.id, right.id]));
        let dag = TestDag::new(
            vec![root.clone(), left, right, head.clone()],
            head.id.into(),
        );
        let mut points = FxHashSet::default();
        get_all_points(&dag, &mut points, &head.id);
        assert_eq!(points.len(), 4);
        assert_eq!(dag.reads.get(), 4);
        dag.reads.set(0);
        assert_eq!(get_end_list(&dag, &head.id.into()), root.id.into());
        assert_eq!(dag.reads.get(), 4);
        dag.reads.set(0);
        assert!(!dfs(&dag, &head.id, &ID::new(9, 0), &FxHashSet::default()));
        assert_eq!(dag.reads.get(), 4);
    }

    #[test]
    fn get_end_list_collects_all_leaf_nodes_reachable_from_start() {
        let graph = forked_graph();

        let ends = get_end_list(&graph, &ID::new(1, 0).into());

        assert_eq!(ends.len(), 2);
        assert!(ends.contains(&ID::new(2, 0)));
        assert!(ends.contains(&ID::new(3, 0)));
        assert!(!ends.contains(&ID::new(1, 0)));
    }

    #[test]
    fn calc_critical_version_dfs_returns_non_start_nodes_when_no_end_is_present() {
        let graph = forked_graph();

        let result = calc_critical_version_dfs(&graph, &ID::new(1, 0).into(), &Frontiers::new());

        assert_eq!(as_set(result), as_set(vec![ID::new(2, 0), ID::new(3, 0)]));
    }

    #[test]
    fn calc_critical_version_dfs_skips_candidates_when_an_end_is_on_every_start_path() {
        let graph = forked_graph();

        let result =
            calc_critical_version_dfs(&graph, &ID::new(1, 0).into(), &ID::new(2, 0).into());

        assert!(result.is_empty());
    }
}
