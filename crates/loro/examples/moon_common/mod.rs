#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use loro::{
    ExpandType, Frontiers, LoroDoc, LoroValue, StyleConfig, StyleConfigMap, Timestamp, TreeParentId,
};
use rand::{rngs::StdRng, Rng, SeedableRng};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RandomOpsProfile {
    GoldenGen,
    JsonSchemaFuzz,
    SnapshotFuzz,
}

pub fn configure_styles(doc: &LoroDoc) {
    let mut styles = StyleConfigMap::new();
    styles.insert(
        "bold".into(),
        StyleConfig {
            expand: ExpandType::After,
        },
    );
    styles.insert(
        "link".into(),
        StyleConfig {
            expand: ExpandType::Before,
        },
    );
    doc.config_text_style(styles);
}

pub fn parse_arg_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.windows(2)
        .find_map(|w| (w[0] == name).then_some(w[1].as_str()))
}

pub fn parse_u64(args: &[String], name: &str, default: u64, usage: fn() -> !) -> u64 {
    match parse_arg_value(args, name) {
        None => default,
        Some(v) => v.parse().unwrap_or_else(|_| usage()),
    }
}

pub fn parse_usize(args: &[String], name: &str, default: usize, usage: fn() -> !) -> usize {
    match parse_arg_value(args, name) {
        None => default,
        Some(v) => v.parse().unwrap_or_else(|_| usage()),
    }
}

pub fn parse_out_dir_or(args: &[String], default: &str) -> PathBuf {
    parse_arg_value(args, "--out-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

pub fn write_json(path: &Path, value: &serde_json::Value) -> anyhow::Result<()> {
    let s = serde_json::to_string_pretty(value)?;
    std::fs::write(path, s)?;
    Ok(())
}

pub fn bin_available(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn repo_root() -> PathBuf {
    // crates/loro -> crates -> repo root
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root")
        .to_path_buf()
}

pub fn build_moon_cli_js(moon_bin: &str) -> anyhow::Result<PathBuf> {
    let root = repo_root();
    let moon_dir = root.join("moon");
    let status = Command::new(moon_bin)
        .current_dir(&moon_dir)
        .args(["build", "--target", "js", "--release", "cmd/loro_codec_cli"])
        .status()?;
    anyhow::ensure!(status.success(), "failed to build MoonBit CLI");
    Ok(moon_dir.join("_build/js/release/build/cmd/loro_codec_cli/loro_codec_cli.js"))
}

pub fn prepare_moon_cli() -> anyhow::Result<(String, PathBuf)> {
    let moon_bin = std::env::var("MOON_BIN").unwrap_or_else(|_| "moon".to_string());
    let node_bin = std::env::var("NODE_BIN").unwrap_or_else(|_| "node".to_string());
    anyhow::ensure!(
        bin_available(&moon_bin, &["version"]),
        "moon not available (set MOON_BIN)"
    );
    anyhow::ensure!(
        bin_available(&node_bin, &["--version"]),
        "node not available (set NODE_BIN)"
    );
    let cli_js = build_moon_cli_js(&moon_bin)?;
    Ok((node_bin, cli_js))
}

fn make_tmp_dir(prefix: &str) -> anyhow::Result<PathBuf> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = std::env::temp_dir().join(format!("{prefix}-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    Ok(tmp)
}

pub fn run_encode_jsonschema(
    node_bin: &str,
    cli_js: &Path,
    input_json: &str,
) -> anyhow::Result<Vec<u8>> {
    let tmp = make_tmp_dir("loro-moon-jsonschema-fuzz")?;
    let in_path = tmp.join("in.json");
    let out_path = tmp.join("out.blob");
    std::fs::write(&in_path, input_json.as_bytes())?;

    let status = Command::new(node_bin)
        .arg(cli_js)
        .args([
            "encode-jsonschema",
            in_path.to_str().unwrap(),
            out_path.to_str().unwrap(),
        ])
        .status()?;
    anyhow::ensure!(status.success(), "node encode-jsonschema failed");

    Ok(std::fs::read(&out_path)?)
}

pub fn run_export_deep_json(node_bin: &str, cli_js: &Path, input: &[u8]) -> anyhow::Result<String> {
    let tmp = make_tmp_dir("loro-moon-snapshot-fuzz")?;
    let in_path = tmp.join("snapshot.blob");
    std::fs::write(&in_path, input)?;

    let out = Command::new(node_bin)
        .arg(cli_js)
        .args(["export-deep-json", in_path.to_str().unwrap()])
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "node export-deep-json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

pub fn first_json_diff_path(
    a: &serde_json::Value,
    b: &serde_json::Value,
    path: &str,
) -> Option<String> {
    use serde_json::Value;
    if a == b {
        return None;
    }
    match (a, b) {
        (Value::Object(ao), Value::Object(bo)) => {
            for (k, av) in ao {
                let Some(bv) = bo.get(k) else {
                    return Some(format!("{path}.{k} (missing rhs)"));
                };
                if let Some(p) = first_json_diff_path(av, bv, &format!("{path}.{k}")) {
                    return Some(p);
                }
            }
            for k in bo.keys() {
                if !ao.contains_key(k) {
                    return Some(format!("{path}.{k} (missing lhs)"));
                }
            }
            Some(path.to_string())
        }
        (Value::Array(aa), Value::Array(ba)) => {
            if aa.len() != ba.len() {
                return Some(format!("{path} (len {} != {})", aa.len(), ba.len()));
            }
            for (i, (av, bv)) in aa.iter().zip(ba.iter()).enumerate() {
                if let Some(p) = first_json_diff_path(av, bv, &format!("{path}[{i}]")) {
                    return Some(p);
                }
            }
            Some(path.to_string())
        }
        _ => Some(path.to_string()),
    }
}

pub fn apply_random_ops(
    doc: &LoroDoc,
    seed: u64,
    ops: usize,
    commit_every: usize,
    peer_ids: &[u64],
    profile: RandomOpsProfile,
) -> anyhow::Result<Vec<Frontiers>> {
    let mut rng = StdRng::seed_from_u64(seed);
    let peer_ids = if peer_ids.is_empty() { &[1] } else { peer_ids };

    configure_styles(doc);

    let mut active_peer = peer_ids[0];
    doc.set_peer_id(active_peer)?;

    let map = doc.get_map("map");
    let list = doc.get_list("list");
    let text = doc.get_text("text");
    let mlist = doc.get_movable_list("mlist");
    let tree = doc.get_tree("tree");
    tree.enable_fractional_index(0);

    let counter = if profile == RandomOpsProfile::GoldenGen {
        None
    } else {
        Some(map.insert_container("counter", loro::LoroCounter::new())?)
    };

    // Stable baseline so root containers don't disappear from deep JSON.
    map.insert("keep", 0)?;
    list.insert(0, 0)?;
    text.insert(0, "hi😀")?;
    mlist.insert(0, 0)?;
    if let Some(c) = &counter {
        c.increment(0.0)?;
    }
    let keep_node = tree.create(None)?;
    tree.get_meta(keep_node)?.insert("title", "keep")?;

    if profile == RandomOpsProfile::GoldenGen && text.len_unicode() >= 2 {
        text.mark(0..2, "bold", true)?;
        if text.len_unicode() >= 3 {
            text.mark(1..3, "link", "https://example.com")?;
        }
        text.unmark(0..1, "bold")?;
    }

    // Ensure nested container coverage (container values in map/list/movable_list).
    let child_map = map.insert_container("child_map", loro::LoroMap::new())?;
    child_map.insert("a", 1)?;
    let child_text = child_map.insert_container("t", loro::LoroText::new())?;
    child_text.insert(0, "inner😀")?;

    let child_list = map.insert_container("child_list", loro::LoroList::new())?;
    child_list.insert(0, "x")?;
    let child_mlist = map.insert_container("child_mlist", loro::LoroMovableList::new())?;
    child_mlist.insert(0, 10)?;
    child_mlist.insert(1, 20)?;
    child_mlist.mov(0, 1)?;

    let child_tree = map.insert_container("child_tree", loro::LoroTree::new())?;
    child_tree.enable_fractional_index(0);
    let child_tree_root = child_tree.create(None)?;
    child_tree.get_meta(child_tree_root)?.insert("m", 1)?;

    let counters: Vec<_> = counter.into_iter().collect();
    let maps = [map.clone(), child_map];
    let lists = [list.clone(), child_list];
    let texts = [text.clone(), child_text];
    let mlists = [mlist.clone(), child_mlist];

    struct TreeCtx {
        tree: loro::LoroTree,
        nodes: Vec<loro::TreeID>,
    }
    let mut trees = [
        TreeCtx {
            tree: tree.clone(),
            nodes: vec![keep_node],
        },
        TreeCtx {
            tree: child_tree,
            nodes: vec![child_tree_root],
        },
    ];

    let mut map_keys: Vec<String> = Vec::new();
    let mut child_map_keys: Vec<String> = Vec::new();
    let mut frontiers: Vec<Frontiers> = Vec::new();

    let op_range = if profile == RandomOpsProfile::GoldenGen {
        18
    } else {
        20
    };

    for i in 0..ops {
        if commit_every > 0 && i > 0 && i % commit_every == 0 && peer_ids.len() > 1 {
            active_peer = peer_ids[rng.gen_range(0..peer_ids.len())];
            doc.set_peer_id(active_peer)?;
        }

        let op_type = rng.gen_range(0..op_range);
        let is_js = profile == RandomOpsProfile::JsonSchemaFuzz;
        let norm = if is_js && (10..=18).contains(&op_type) {
            op_type - 1
        } else {
            op_type
        };
        match (is_js, op_type, norm) {
            (_, 0, _) => {
                let key = format!("k{}", rng.gen::<u32>());
                map.insert(&key, rng.gen::<i32>())?;
                map_keys.push(key);
            }
            (_, 1, _) => {
                let key = format!("k{}", rng.gen::<u32>());
                let value = if rng.gen::<bool>() {
                    LoroValue::from(rng.gen::<bool>())
                } else {
                    LoroValue::Null
                };
                map.insert(&key, value)?;
                map_keys.push(key);
            }
            (_, 2, _) => {
                let (target, keys) = if rng.gen::<bool>() {
                    (&maps[0], &mut map_keys)
                } else {
                    (&maps[1], &mut child_map_keys)
                };
                let key = format!("v{}", rng.gen::<u32>());
                match rng.gen_range(0..3) {
                    0 => target.insert(&key, "str😀")?,
                    1 => target.insert(&key, rng.gen::<f64>() - 0.5)?,
                    _ => target.insert(&key, vec![0u8, 1, 2, rng.gen::<u8>()])?,
                }
                keys.push(key);
            }
            (_, 3, _) => {
                let res = if !map_keys.is_empty() && rng.gen::<bool>() {
                    let idx = rng.gen_range(0..map_keys.len());
                    let key = map_keys.swap_remove(idx);
                    Some(map.delete(&key))
                } else if !child_map_keys.is_empty() {
                    let idx = rng.gen_range(0..child_map_keys.len());
                    let key = child_map_keys.swap_remove(idx);
                    Some(maps[1].delete(&key))
                } else {
                    None
                };
                if profile != RandomOpsProfile::SnapshotFuzz {
                    res.transpose()?;
                }
            }
            (_, 4, _) => {
                let target = &lists[rng.gen_range(0..lists.len())];
                let index = rng.gen_range(0..=target.len());
                target.insert(index, rng.gen::<i32>())?;
            }
            (_, 5, _) => {
                let target = &lists[rng.gen_range(0..lists.len())];
                if !target.is_empty() {
                    let index = rng.gen_range(0..target.len());
                    let max_len = (target.len() - index).min(3);
                    let len = rng.gen_range(1..=max_len);
                    target.delete(index, len)?;
                }
            }
            (_, 6, _) => {
                let target = &texts[rng.gen_range(0..texts.len())];
                let index = rng.gen_range(0..=target.len_unicode());
                let s = if is_js {
                    "x😀"
                } else {
                    match rng.gen_range(0..8) {
                        0 => "a",
                        1 => "b",
                        2 => "Z",
                        3 => "😀",
                        4 => "中",
                        5 => "ab",
                        6 => "😀!",
                        _ => "!",
                    }
                };
                target.insert(index, s)?;
            }
            (_, 7, _) => {
                let target = &texts[rng.gen_range(0..texts.len())];
                let len_u = target.len_unicode();
                if len_u > 0 {
                    let index = rng.gen_range(0..len_u);
                    let max_len = (len_u - index).min(3);
                    let len = rng.gen_range(1..=max_len);
                    target.delete(index, len)?;
                }
            }
            (false, 8, _) => {
                let target = &texts[rng.gen_range(0..texts.len())];
                let len_u = target.len_unicode();
                if len_u >= 2 {
                    let start = rng.gen_range(0..len_u - 1);
                    let end = rng.gen_range(start + 1..=len_u);
                    if rng.gen::<bool>() {
                        let key = if rng.gen::<bool>() { "bold" } else { "link" };
                        let value: LoroValue = if key == "bold" {
                            LoroValue::from(true)
                        } else {
                            LoroValue::from("https://loro.dev")
                        };
                        let _ = target.mark(start..end, key, value);
                    } else {
                        let key = if rng.gen::<bool>() { "bold" } else { "link" };
                        let _ = target.unmark(start..end, key);
                    }
                }
            }
            (true, 8, _) => {
                let target = &texts[rng.gen_range(0..texts.len())];
                if target.len_unicode() >= 2 {
                    let start = rng.gen_range(0..target.len_unicode());
                    let end = rng.gen_range(start..=target.len_unicode());
                    let _ = target.mark(start..end, "bold", true);
                }
            }
            (true, 9, _) => {
                let target = &texts[rng.gen_range(0..texts.len())];
                if target.len_unicode() >= 1 {
                    let start = rng.gen_range(0..target.len_unicode());
                    let end = rng.gen_range(start..=target.len_unicode());
                    let _ = target.unmark(start..end, "bold");
                }
            }
            (_, _, 9) => {
                let target = &mlists[rng.gen_range(0..mlists.len())];
                let index = rng.gen_range(0..=target.len());
                target.insert(index, rng.gen::<i32>())?;
            }
            (_, _, 10) => {
                let target = &mlists[rng.gen_range(0..mlists.len())];
                if !target.is_empty() {
                    let index = rng.gen_range(0..target.len());
                    let max_len = (target.len() - index).min(3);
                    let len = rng.gen_range(1..=max_len);
                    target.delete(index, len)?;
                }
            }
            (_, _, 11) => {
                let target = &mlists[rng.gen_range(0..mlists.len())];
                if !target.is_empty() {
                    let index = rng.gen_range(0..target.len());
                    target.set(index, rng.gen::<i32>())?;
                }
            }
            (_, _, 12) => {
                let target = &mlists[rng.gen_range(0..mlists.len())];
                if target.len() >= 2 {
                    let from = rng.gen_range(0..target.len());
                    let to = rng.gen_range(0..target.len());
                    let _ = target.mov(from, to);
                }
            }
            (_, _, 13) => {
                let t = &mut trees[rng.gen_range(0..trees.len())];
                let parent = if t.nodes.is_empty() || rng.gen::<bool>() {
                    TreeParentId::Root
                } else {
                    TreeParentId::from(t.nodes[rng.gen_range(0..t.nodes.len())])
                };
                let id = t.tree.create(parent)?;
                t.nodes.push(id);
            }
            (_, _, 14) => {
                let t = &mut trees[rng.gen_range(0..trees.len())];
                if t.nodes.len() >= 2 {
                    let target = t.nodes[rng.gen_range(0..t.nodes.len())];
                    let parent = if rng.gen::<bool>() {
                        TreeParentId::Root
                    } else {
                        TreeParentId::from(t.nodes[rng.gen_range(0..t.nodes.len())])
                    };
                    let _ = t.tree.mov(target, parent);
                }
            }
            (_, _, 15) => {
                let t = &mut trees[rng.gen_range(0..trees.len())];
                if t.nodes.len() > 1 {
                    let idx = rng.gen_range(0..t.nodes.len());
                    let id = t.nodes.swap_remove(idx);
                    let _ = t.tree.delete(id);
                }
            }
            (_, _, 16) => {
                let t = &mut trees[rng.gen_range(0..trees.len())];
                if !t.nodes.is_empty() {
                    let id = t.nodes[rng.gen_range(0..t.nodes.len())];
                    if let Ok(meta) = t.tree.get_meta(id) {
                        let key = format!("m{}", rng.gen::<u8>());
                        let _ = meta.insert(&key, rng.gen::<i32>());
                    }
                }
            }
            (_, _, 17) => {
                if rng.gen::<bool>() {
                    let target = &lists[rng.gen_range(0..lists.len())];
                    let index = rng.gen_range(0..=target.len());
                    let _ = target.insert_container(index, loro::LoroMap::new());
                } else {
                    let target = &mlists[rng.gen_range(0..mlists.len())];
                    let index = rng.gen_range(0..=target.len());
                    let _ = target.insert_container(index, loro::LoroText::new());
                }
            }
            (false, 18, _) => {
                let target = &counters[rng.gen_range(0..counters.len())];
                let x = (rng.gen::<f64>() - 0.5) * 10.0;
                let _ = target.increment(x);
            }
            (false, 19, _) => {
                let target = &counters[rng.gen_range(0..counters.len())];
                let x = (rng.gen::<f64>() - 0.5) * 10.0;
                let _ = target.decrement(x);
            }
            (true, 19, _) => {
                let target = &counters[rng.gen_range(0..counters.len())];
                let x = (rng.gen::<f64>() - 0.5) * 10.0;
                if rng.gen::<bool>() {
                    let _ = target.increment(x);
                } else {
                    let _ = target.decrement(x);
                }
            }
            _ => unreachable!(),
        }

        if commit_every > 0 && (i + 1) % commit_every == 0 {
            let msg = format!("commit-{} seed={} peer={}", i + 1, seed, active_peer);
            doc.set_next_commit_message(&msg);
            doc.set_next_commit_timestamp(i as Timestamp);
            doc.commit();
            if profile == RandomOpsProfile::JsonSchemaFuzz {
                let f = doc.state_frontiers();
                if frontiers.last() != Some(&f) {
                    frontiers.push(f);
                }
            }
        }
    }

    let msg = format!("final seed={seed} ops={ops}");
    doc.set_next_commit_message(&msg);
    doc.set_next_commit_timestamp(ops as Timestamp);
    doc.commit();
    if profile == RandomOpsProfile::JsonSchemaFuzz {
        let f = doc.state_frontiers();
        if frontiers.last() != Some(&f) {
            frontiers.push(f);
        }
    }

    Ok(frontiers)
}
