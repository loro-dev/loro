mod moon_common;

use std::borrow::Cow;
use std::time::{SystemTime, UNIX_EPOCH};

use loro::{Container, ExportMode, Frontiers, LoroDoc, ToJson, ValueOrContainer, VersionVector};
use moon_common::{
    apply_random_ops, configure_styles, first_json_diff_path, parse_out_dir_or, parse_u64,
    parse_usize, prepare_moon_cli, run_encode_jsonschema, write_json, RandomOpsProfile,
};
use rand::{rngs::StdRng, Rng, SeedableRng};

fn usage() -> ! {
    eprintln!(
        r#"moon_jsonschema_fuzz (loro)

Randomly generate Loro ops in Rust, export JsonSchema updates, then ask MoonBit to
encode them into a FastUpdates (mode=4) blob. Import the blob back in Rust and
validate the final state matches.

This is a semantic test for Moon `encode-jsonschema` (JsonSchema -> binary Updates).

Usage:
  MOON_BIN=~/.moon/bin/moon NODE_BIN=node \
  cargo run -p loro --example moon_jsonschema_fuzz -- \
    --iters <n> [--seed <u64>] [--ops <n>] [--commit-every <n>] [--peers <n>] [--out-dir <dir>]

If a mismatch happens, this tool writes a reproducible case into:
  <out-dir>/case-<seed>/

"#
    );
    std::process::exit(2);
}

fn frontiers_sorted_strings(frontiers: &Frontiers) -> Vec<String> {
    let mut ids: Vec<String> = frontiers.iter().map(|id| id.to_string()).collect();
    ids.sort();
    ids
}

fn richtext_json_child_text(doc: &LoroDoc) -> anyhow::Result<serde_json::Value> {
    let map = doc.get_map("map");
    let Some(ValueOrContainer::Container(Container::Map(child_map))) = map.get("child_map") else {
        anyhow::bail!("missing map.child_map container")
    };
    let Some(ValueOrContainer::Container(Container::Text(child_text))) = child_map.get("t") else {
        anyhow::bail!("missing map.child_map.t container")
    };
    Ok(child_text.get_richtext_value().to_json_value())
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        usage();
    }

    let iters = parse_usize(&args, "--iters", 100, usage);
    if iters == 0 {
        usage();
    }

    let ops = parse_usize(&args, "--ops", 200, usage);
    let commit_every = parse_usize(&args, "--commit-every", 20, usage);
    let peers_n = parse_usize(&args, "--peers", 3, usage).max(1);

    let seed = parse_u64(
        &args,
        "--seed",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        usage,
    );

    let out_dir = parse_out_dir_or(&args, "moon_jsonschema_fuzz_artifacts");
    std::fs::create_dir_all(&out_dir)?;

    let (node_bin, cli_js) = prepare_moon_cli()?;

    let peer_ids: Vec<u64> = (1..=peers_n as u64).collect();

    for i in 0..iters {
        let case_seed = seed.wrapping_add(i as u64);

        let doc = LoroDoc::new();
        let commit_frontiers = apply_random_ops(
            &doc,
            case_seed,
            ops,
            commit_every,
            &peer_ids,
            RandomOpsProfile::JsonSchemaFuzz,
        )?;

        let expected_local = doc.get_deep_value().to_json_value();
        let end = doc.oplog_vv();

        // Choose a deterministic starting point (empty or a commit frontier).
        let mut rng = StdRng::seed_from_u64(case_seed ^ 0xD1B5_4A32_D192_ED03);
        let mut starts: Vec<Option<Frontiers>> = vec![None];
        let end_frontiers = commit_frontiers
            .last()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("missing end frontiers"))?;
        for f in &commit_frontiers {
            if f != &end_frontiers {
                starts.push(Some(f.clone()));
            }
        }
        let start_frontiers: Option<Frontiers> = starts[rng.gen_range(0..starts.len())].clone();

        let (start_vv, base_snapshot_blob) = match &start_frontiers {
            None => (VersionVector::default(), None),
            Some(f) => {
                let vv: VersionVector = doc
                    .frontiers_to_vv(f)
                    .ok_or_else(|| anyhow::anyhow!("failed to convert frontiers to vv"))?;
                let base_snapshot = doc.export(ExportMode::SnapshotAt {
                    version: Cow::Borrowed(f),
                })?;
                (vv, Some(base_snapshot))
            }
        };

        let rust_updates_blob = doc.export(ExportMode::Updates {
            from: Cow::Borrowed(&start_vv),
        })?;
        let expected_doc = LoroDoc::new();
        configure_styles(&expected_doc);
        if let Some(base_snapshot) = &base_snapshot_blob {
            expected_doc.import(base_snapshot)?;
        }
        expected_doc.import(&rust_updates_blob)?;
        let expected = expected_doc.get_deep_value().to_json_value();

        let schema = doc.export_json_updates(&start_vv, &end).unwrap();
        let json = serde_json::to_string(&schema)?;

        let out_blob = run_encode_jsonschema(&node_bin, &cli_js, &json)?;
        let got_doc = LoroDoc::new();
        configure_styles(&got_doc);
        if let Some(base_snapshot) = &base_snapshot_blob {
            got_doc.import(base_snapshot)?;
        }
        got_doc.import(&out_blob)?;
        let got = got_doc.get_deep_value().to_json_value();

        let expected_vv = expected_doc.oplog_vv();
        let got_vv = got_doc.oplog_vv();

        let expected_frontiers = expected_doc.state_frontiers();
        let got_frontiers = got_doc.state_frontiers();
        let end_frontiers = doc.state_frontiers();

        let expected_rich_root = expected_doc
            .get_text("text")
            .get_richtext_value()
            .to_json_value();
        let got_rich_root = got_doc
            .get_text("text")
            .get_richtext_value()
            .to_json_value();
        let expected_rich_child = richtext_json_child_text(&expected_doc)?;
        let got_rich_child = richtext_json_child_text(&got_doc)?;

        let ok = got == expected
            && got_vv == end
            && expected_vv == end
            && frontiers_sorted_strings(&got_frontiers) == frontiers_sorted_strings(&end_frontiers)
            && frontiers_sorted_strings(&expected_frontiers)
                == frontiers_sorted_strings(&end_frontiers)
            && got_rich_root == expected_rich_root
            && got_rich_child == expected_rich_child;

        if !ok {
            let case_dir = out_dir.join(format!("case-{case_seed}"));
            std::fs::create_dir_all(&case_dir)?;

            std::fs::write(case_dir.join("schema.json"), &json)?;
            std::fs::write(case_dir.join("updates_moon.blob"), &out_blob)?;
            std::fs::write(case_dir.join("updates_rust.blob"), &rust_updates_blob)?;

            if let Some(base_snapshot) = &base_snapshot_blob {
                std::fs::write(case_dir.join("base_snapshot.blob"), base_snapshot)?;
            }

            write_json(&case_dir.join("expected.json"), &expected)?;
            write_json(&case_dir.join("got.json"), &got)?;
            write_json(&case_dir.join("expected_local.json"), &expected_local)?;
            write_json(
                &case_dir.join("expected_richtext_root.json"),
                &expected_rich_root,
            )?;
            write_json(&case_dir.join("got_richtext_root.json"), &got_rich_root)?;
            write_json(
                &case_dir.join("expected_richtext_child.json"),
                &expected_rich_child,
            )?;
            write_json(&case_dir.join("got_richtext_child.json"), &got_rich_child)?;

            let start_ids: Option<Vec<String>> = start_frontiers
                .as_ref()
                .map(|f| f.iter().map(|id| id.to_string()).collect());
            let meta = serde_json::json!({
                "seed": case_seed,
                "ops": ops,
                "commit_every": commit_every,
                "peers": peer_ids,
                "start_frontiers": start_ids,
                "end_frontiers": frontiers_sorted_strings(&end_frontiers),
                "expected_frontiers": frontiers_sorted_strings(&expected_frontiers),
                "got_frontiers": frontiers_sorted_strings(&got_frontiers),
                "end_vv": format!("{end:?}"),
                "expected_vv": format!("{expected_vv:?}"),
                "got_vv": format!("{got_vv:?}"),
                "diff_path": first_json_diff_path(&got, &expected, "$"),
                "local_diff_path": first_json_diff_path(&got, &expected_local, "$"),
                "richtext_root_diff_path": first_json_diff_path(&got_rich_root, &expected_rich_root, "$"),
                "richtext_child_diff_path": first_json_diff_path(&got_rich_child, &expected_rich_child, "$"),
            });
            write_json(&case_dir.join("meta.json"), &meta)?;

            anyhow::bail!(
                "encode-jsonschema mismatch (seed={case_seed}); artifacts written to {}",
                case_dir.display()
            );
        }

        if (i + 1) % 50 == 0 {
            eprintln!("ok: {}/{} (seed={case_seed})", i + 1, iters);
        }
    }

    eprintln!("ok: all {iters} iterations passed (base_seed={seed})");
    Ok(())
}
