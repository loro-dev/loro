//! The seven fixed regression cases reported by Stephen Romano in #1392.
//! Exercise the public library build, where change bodies stay lazy.
use loro::{ExportMode, LoroDoc};
use loro_kv_store::compress::{compress, decompress, CompressionType};

fn checksum(bytes: &[u8]) -> [u8; 4] {
    xxhash_rust::xxh32::xxh32(bytes, u32::from_le_bytes(*b"LORO")).to_le_bytes()
}

fn size(bytes: &[u8]) -> usize {
    u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize
}

#[test]
fn snapshot_errors_are_atomic_even_with_valid_checksums() {
    let map = LoroDoc::new();
    map.set_peer_id(1).unwrap();
    map.get_map("m").insert("a", 1).unwrap();
    map.commit();
    let tree = LoroDoc::new();
    tree.set_peer_id(1).unwrap();
    tree.get_tree("t").create(None).unwrap();
    tree.commit();
    let history = LoroDoc::new();
    history.set_peer_id(1).unwrap();
    history.set_change_merge_interval(-1);
    history.get_map("m").insert("a0", 1).unwrap();
    history.commit();
    let other = history.fork();
    other.set_peer_id(2).unwrap();
    other.get_map("m").insert("b0", 2).unwrap();
    history
        .import(&other.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    history.get_map("m").insert("c0", 3).unwrap();
    history.commit();

    for (case, source, state, offset, before, after) in [
        ("read-sstable", &map, true, 20, 0, 1),
        ("read-container", &map, true, 0, 0, 1),
        ("import-sstable", &map, false, 60, 0, 16),
        ("export-vv", &map, false, 75, 2, 18),
        ("unwrap-container-id", &tree, true, 11, 3, 1),
        ("unwrap-tree-meta", &tree, true, 16, 3, 1),
        ("dag-cycle", &history, false, 23, 1, 0),
    ] {
        let good = source.export(ExportMode::Snapshot).unwrap();
        // Each fixture has just one block per table. Keep the index entries
        // untouched and update the lengths if recompression changes the size.
        let prefix = if state { 26 + size(&good[22..]) } else { 22 };
        let end = prefix + 4 + size(&good[prefix..]);
        let table = &good[prefix + 4..end];
        let index = size(&table[table.len() - 4..]);
        assert_eq!(size(&table[index..]), 1);
        let start = size(&table[index + 4..]);
        let key_len = u16::from_le_bytes(table[index + 8..index + 10].try_into().unwrap()) as usize;
        let codec = CompressionType::try_from(table[index + 10 + key_len] & 0x7f).unwrap();
        let mut data = Vec::new();
        decompress(&mut data, table[start..index - 4].to_vec().into(), codec).unwrap();
        assert_eq!(data[offset], before, "{case}");
        data[offset] = after;
        let mut block = Vec::new();
        compress(&mut block, &data, codec);
        let mut updated = table[..start].to_vec();
        updated.extend(&block);
        updated.extend(checksum(&block));
        let index_offset = updated.len() as u32;
        updated.extend(&table[index..table.len() - 4]);
        updated.extend(index_offset.to_le_bytes());
        let mut bad = good[..prefix].to_vec();
        bad.extend((updated.len() as u32).to_le_bytes());
        bad.extend(updated);
        bad.extend(&good[end..]);
        let sum = checksum(&bad[20..]);
        bad[16..20].copy_from_slice(&sum);

        let doc = LoroDoc::new();
        let original = doc.get_deep_value();
        assert!(doc.import(&bad).is_err(), "{case}");
        assert!(
            doc.import_batch(std::slice::from_ref(&bad)).is_err(),
            "{case}"
        );
        assert!(LoroDoc::from_snapshot(&bad).is_err(), "{case}");
        assert!(LoroDoc::from_snapshot_bytes(bad.into()).is_err(), "{case}");
        assert!(doc.oplog_vv().is_empty(), "{case}");
        assert_eq!(doc.get_deep_value(), original, "{case}");
        doc.import(&good).unwrap();
        assert_eq!(doc.get_deep_value(), source.get_deep_value(), "{case}");
        doc.export(ExportMode::state_only(None)).unwrap();
    }
}
