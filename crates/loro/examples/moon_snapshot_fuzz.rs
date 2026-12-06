mod moon_common;

use std::time::{SystemTime, UNIX_EPOCH};

use loro::{ExportMode, LoroDoc, ToJson};
use moon_common::{
    apply_random_ops, parse_out_dir_or, parse_u64, parse_usize, prepare_moon_cli,
    run_export_deep_json, write_json, RandomOpsProfile,
};
use serde_json::Value;

fn usage() -> ! {
    eprintln!(
        r#"moon_snapshot_fuzz (loro)

Randomly generate Loro ops in Rust, export a FastSnapshot, then ask MoonBit to
decode the snapshot and output deep JSON. The deep JSON must match Rust `get_deep_value()`.

Usage:
  MOON_BIN=~/.moon/bin/moon NODE_BIN=node \
  cargo run -p loro --example moon_snapshot_fuzz -- \
    --iters <n> [--seed <u64>] [--ops <n>] [--commit-every <n>] [--peers <n>] [--out-dir <dir>]

If a mismatch happens, this tool writes a reproducible case into:
  <out-dir>/case-<seed>/

"#
    );
    std::process::exit(2);
}

fn json_number_eq(a: &serde_json::Number, b: &serde_json::Number) -> bool {
    if a.is_f64() || b.is_f64() {
        match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        }
    } else {
        a == b
    }
}

fn json_value_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => json_number_eq(x, y),
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys.iter()).all(|(x, y)| json_value_eq(x, y))
        }
        (Value::Object(mx), Value::Object(my)) => {
            if mx.len() != my.len() {
                return false;
            }
            mx.iter()
                .all(|(k, vx)| my.get(k).is_some_and(|vy| json_value_eq(vx, vy)))
        }
        _ => false,
    }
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
    let peers_n = parse_usize(&args, "--peers", 1, usage).max(1);

    let seed = parse_u64(
        &args,
        "--seed",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        usage,
    );

    let out_dir = parse_out_dir_or(&args, "moon_snapshot_fuzz_artifacts");
    std::fs::create_dir_all(&out_dir)?;

    let (node_bin, cli_js) = prepare_moon_cli()?;

    let peer_ids: Vec<u64> = (1..=peers_n as u64).collect();

    for i in 0..iters {
        let case_seed = seed.wrapping_add(i as u64);

        let doc = LoroDoc::new();
        apply_random_ops(
            &doc,
            case_seed,
            ops,
            commit_every,
            &peer_ids,
            RandomOpsProfile::SnapshotFuzz,
        )?;
        let snapshot = doc.export(ExportMode::Snapshot)?;

        let expected = doc.get_deep_value().to_json_value();
        let moon_json = run_export_deep_json(&node_bin, &cli_js, &snapshot)?;
        let got: Value = serde_json::from_str(&moon_json)?;

        if !json_value_eq(&expected, &got) {
            let case_dir = out_dir.join(format!("case-{case_seed}"));
            std::fs::create_dir_all(&case_dir)?;
            std::fs::write(case_dir.join("snapshot.blob"), &snapshot)?;
            write_json(&case_dir.join("expected.json"), &expected)?;
            write_json(&case_dir.join("moon.parsed.json"), &got)?;
            std::fs::write(case_dir.join("moon.raw.json"), &moon_json)?;
            let meta = serde_json::json!({
                "seed": case_seed,
                "ops": ops,
                "commit_every": commit_every,
                "peers": peer_ids,
            });
            write_json(&case_dir.join("meta.json"), &meta)?;

            anyhow::bail!(
                "deep-json mismatch (seed={case_seed}); artifacts written to {}",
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
