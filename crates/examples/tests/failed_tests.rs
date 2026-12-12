#![allow(unexpected_cfgs)]
use bench_utils::{
    json::{
        JsonAction::{self, *},
        LoroValue::{self, Bool, Null},
    },
    Action::{self as BenchAction, SyncAll},
    SyncKind::{self, Fit, OnlyLastOpFromEachPeer as Last, Snapshot},
};
use examples::json::fuzz;
use loro::loro_value;

#[ctor::ctor]
fn init_color_backtrace() {
    color_backtrace::install();
}

type JsonAct = BenchAction<JsonAction>;

trait PushAct {
    fn push_into(self, out: &mut Vec<JsonAct>);
}

impl PushAct for JsonAct {
    fn push_into(self, out: &mut Vec<JsonAct>) {
        out.push(self);
    }
}

struct RepSyncAll(usize);

impl PushAct for RepSyncAll {
    fn push_into(self, out: &mut Vec<JsonAct>) {
        out.resize(out.len() + self.0, SyncAll);
    }
}

macro_rules! acts {
    ($($item:expr),* $(,)?) => {{
        let mut v = Vec::new();
        $(PushAct::push_into($item, &mut v);)*
        v
    }};
}

fn rep_sa(n: usize) -> RepSyncAll {
    RepSyncAll(n)
}
fn act(peer: usize, action: JsonAction) -> JsonAct {
    BenchAction::Action { peer, action }
}
fn sy(from: usize, to: usize, kind: SyncKind) -> JsonAct {
    BenchAction::Sync { from, to, kind }
}
fn ins_list(peer: usize, index: usize, value: LoroValue) -> JsonAct {
    act(peer, InsertList { index, value })
}
fn del_list(peer: usize, index: usize) -> JsonAct {
    act(peer, DeleteList { index })
}
fn ins_text(peer: usize, index: usize, s: &str) -> JsonAct {
    act(peer, InsertText { index, s: s.into() })
}
fn del_text(peer: usize, index: usize, len: usize) -> JsonAct {
    act(peer, DeleteText { index, len })
}
fn ins_map(peer: usize, key: &str, value: impl Into<LoroValue>) -> JsonAct {
    act(
        peer,
        InsertMap {
            key: key.into(),
            value: value.into(),
        },
    )
}

#[test]
fn fuzz_json() {
    fuzz(
        5,
        &acts![
            ins_list(5280832617179597129, 311, Bool(true)),
            del_list(8174158055725953393, 341),
            sy(18446543177843820913, 5280832620235194367, Fit),
            del_list(8174439530700032329, 341),
            sy(8174439528799404056, 8174439530702664049, Snapshot),
            del_list(8174439043468105841, 341),
            ins_list(5280832617179597129, 311, Bool(true)),
            ins_list(5280832617179597129, 341, Bool(true)),
            del_list(8174439139858008393, 341),
            sy(8174439393263710577, 7586675626393291081, Fit),
            sy(8174439530702664049, 8174439530702664049, Fit),
            ins_list(5280832685899073865, 351, Bool(true)),
            ins_list(5280832789652009216, 311, Bool(true)),
            sy(8174439358230251889, 8174439530702664049, Snapshot),
            del_list(8174439530700032329, 341),
            sy(5280832617178745161, 5280832617179597129, Snapshot),
            ins_list(5280832616743389513, 311, Bool(true)),
            sy(5280832617853317489, 8174439530702664049, Snapshot),
            ins_list(5280832617179593801, 311, Bool(true)),
            del_list(5280876597644708169, 341),
            sy(8174439530702664049, 5280876770117120369, Last),
            SyncAll,
            del_text(8174439358230251849, 960, 126),
            ins_list(18404522827202906441, 311, Bool(true)),
            del_list(8174439530700032329, 341),
            sy(8174439528799404056, 5292135769185546609, Fit),
            ins_list(5280832617179596873, 311, Bool(true)),
            ins_list(5292135596713134409, 311, Bool(true)),
            sy(8174439526407696753, 8174439530702664049, Snapshot),
            ins_list(8174439498734632959, 311, Bool(true)),
            ins_list(5833687803971913, 301, Bool(true)),
            sy(8174439530702664049, 8174439530702664049, Fit),
            rep_sa(2),
            del_list(5280832617179597129, 311),
            sy(8174439530702664049, 8174439530702664049, Fit),
            sy(8163136378478610801, 8174439139858008393, Snapshot),
            sy(8174439530702664049, 18395314732082491761, Snapshot),
            ins_list(5280832617179597129, 303, Bool(true)),
            sy(8174439530702664049, 8174439530702664049, Fit),
            ins_list(8174412969951185225, 351, Bool(true)),
            sy(8174439530702664049, 8163136378699346289, Snapshot),
            sy(5280876770117120369, 5280832617179597116, Fit),
            del_list(5280832634359466315, 341),
            sy(8174439530702664049, 8174439358230251849, Snapshot),
            rep_sa(14),
            sy(16090538600105537827, 936747706152398848, Last),
            del_list(8174439530702653769, 341),
            sy(8174395377765151089, 8174439530702664049, Snapshot),
            ins_list(5280832617179597129, 311, Bool(true)),
            del_list(8174439530700032329, 341),
            sy(5277173443156078961, 5280832617179597129, Fit),
            ins_list(8174439358230513993, 351, Bool(true)),
            sy(8174439530702664049, 5280832617178745161, Fit),
            del_list(5280832617179728201, 341),
            sy(18446744073709515121, 18446744073709551615, Last),
            rep_sa(6),
            del_text(18446744073709551615, 960, 126),
            sy(1412722910008930673, 18380137171932733261, Snapshot),
            ins_map(0, "", Null),
        ],
    )
}

#[test]
fn fuzz_json_1() {
    let mut map = loro_value!({"": "test"});
    for _ in 0..64 {
        map = loro_value!({"": map});
    }

    let mut list = loro_value!([map]);
    for _ in 0..64 {
        list = loro_value!([list, 9]);
    }

    fuzz(
        5,
        &[ins_map(35184913762633, "\0IIIIIIIIIIIIIIIIIII\0\0", list)],
    );
}

#[test]
fn fuzz_json_2_decode_snapshot_that_activate_pending_changes() {
    fuzz(
        5,
        &acts![
            ins_text(44971974514245632, 228, "0\0\0"),
            SyncAll,
            ins_text(23939170762752, 404, "C\u{b}0\0\u{15555}"),
            sy(10778685752873424277, 52870070483605, Last),
            ins_map(6128427715264512, "", ""),
            del_list(10778685752873447424, 368),
            sy(10778685752873440661, 10778685752873424277, Last),
            sy(10778685752873424277, 18395315059780064661, Last),
            rep_sa(2),
            sy(445944668984725, 256, Snapshot),
            ins_text(562699868423424, 228, "\0\0"),
            SyncAll,
            ins_map(0, "", Null),
        ],
    )
}

#[test]
fn fuzz_json_3_frontiers_were_wrong_after_importing_pending_changes() {
    fuzz(
        5,
        &[
            ins_list(4, 0, Bool(true)),
            ins_text(0, 0, "aś\0\u{6}\u{13}\0\0\0*0"),
            sy(0, 4, Fit),
            ins_list(4, 1, Bool(true)),
            sy(4, 1, Last),
            sy(0, 1, Fit),
            ins_list(1, 2, Bool(true)),
        ],
    )
}
