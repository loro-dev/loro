mod moon_common;

use std::borrow::Cow;
use std::path::PathBuf;

use loro::{ExportMode, LoroDoc, ToJson, VersionVector};
use moon_common::{
    apply_random_ops, parse_arg_value, parse_u64, parse_usize, write_json, RandomOpsProfile,
};

fn usage() -> ! {
    eprintln!(
        r#"moon_golden_gen (loro)

Generate a deterministic random Loro document and export:
- FastUpdates (binary) + JsonUpdates (JsonSchema)
- FastSnapshot (binary) + deep JSON (get_deep_value)

Usage:
  cargo run -p loro --example moon_golden_gen -- \
    --out-dir <dir> [--seed <u64>] [--ops <n>] [--commit-every <n>] [--peers <n>]

Outputs in <dir>:
  - updates.blob
  - updates.json
  - snapshot.blob
  - snapshot.deep.json
  - meta.json
"#
    );
    std::process::exit(2);
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        usage();
    }

    let out_dir = parse_arg_value(&args, "--out-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| usage());
    let seed = parse_u64(&args, "--seed", 1, usage);
    let ops = parse_usize(&args, "--ops", 200, usage);
    let commit_every = parse_usize(&args, "--commit-every", 20, usage);
    let peers = parse_usize(&args, "--peers", 1, usage);

    std::fs::create_dir_all(&out_dir)?;

    let doc = LoroDoc::new();
    let peer_ids: Vec<u64> = (1..=peers.max(1) as u64).collect();
    apply_random_ops(
        &doc,
        seed,
        ops,
        commit_every,
        &peer_ids,
        RandomOpsProfile::GoldenGen,
    )?;

    let start = VersionVector::default();
    let end = doc.oplog_vv();

    let updates_blob = doc.export(ExportMode::Updates {
        from: Cow::Borrowed(&start),
    })?;
    std::fs::write(out_dir.join("updates.blob"), &updates_blob)?;

    let updates_schema = doc.export_json_updates(&start, &end).unwrap();
    let updates_json = serde_json::to_value(&updates_schema)?;
    write_json(&out_dir.join("updates.json"), &updates_json)?;

    let snapshot_blob = doc.export(ExportMode::Snapshot)?;
    std::fs::write(out_dir.join("snapshot.blob"), &snapshot_blob)?;

    let deep = doc.get_deep_value().to_json_value();
    write_json(&out_dir.join("snapshot.deep.json"), &deep)?;

    let meta = serde_json::json!({
        "seed": seed,
        "ops": ops,
        "commit_every": commit_every,
        "peers": peers,
    });
    write_json(&out_dir.join("meta.json"), &meta)?;

    Ok(())
}
