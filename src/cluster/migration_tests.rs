use std::collections::BTreeMap;

use super::*;
use crate::cluster::route::apply_meta_command;
use crate::cluster::types::NodeEndpoint;
use crate::codec::{SubkeyTag, encode_meta_key, encode_subkey};
use crate::common::key_slot;
use crate::storage::CfKind;
use crate::storage::StorageOp;

#[test]
fn clu_mig_01_fence_and_cutover_self_loop_guard() {
    let fence = SlotOwnerFence::new();
    let k = b"{mig_fence}:k1";
    let slot = key_slot(k);
    let op_meta = StorageOp::Put {
        cf: CfKind::Meta,
        key: encode_meta_key(k),
        value: b"v1".to_vec(),
    };
    let op_sub = StorageOp::Put {
        cf: CfKind::Subkey,
        key: encode_subkey(k, 1, SubkeyTag::Hash, b"f1"),
        value: b"v2".to_vec(),
    };

    // 路由版本推进至 group 2 (v10) 后, 拦截旧源组 1 的延迟写与旧 SST, 允许高版本回迁
    fence.advance_range(slot, slot + 1, 2, 10);
    assert!(!fence.should_apply_op(1, &op_meta));
    assert!(!fence.should_apply_op(1, &op_sub));
    assert!(fence.should_apply_op(2, &op_meta));
    assert!(!fence.should_install_sst(1, slot, slot + 1, 9));
    assert!(fence.should_install_sst(1, slot, slot + 1, 11));

    // 测试 MetaCommand 区间命令与 CuttingOver 自环防卫
    let mut nodes = BTreeMap::new();
    for nid in 1..=2u64 {
        nodes.insert(
            nid,
            NodeEndpoint {
                node_id: nid,
                client_addr: format!("127.0.0.1:{}", 7000 + nid),
                raft_addr: format!("127.0.0.1:{}", 17000 + nid),
            },
        );
    }
    let mut snap = RouteSnapshot::new_uniform(nodes, 2);
    apply_meta_command(
        &mut snap,
        &MetaCommand::UpdateGroupLeader {
            group_id: 2,
            leader: Some(2),
        },
    );
    apply_meta_command(
        &mut snap,
        &MetaCommand::SetSlotRangeState {
            slot_start: 0,
            slot_end: 4,
            state: SlotState::CuttingOver { target_group: 2 },
        },
    );
    // 源节点收到写返回 ASK 指向节点 2; 目标节点 2 收到 ASKING 返回 TRYAGAIN 防止自环
    assert!(matches!(
        snap.route_slot_for_test(1, 0, true, false, false),
        Err(Error::Ask { slot: 0, ref addr }) if addr == "127.0.0.1:7002"
    ));
    assert!(matches!(
        snap.route_slot_for_test(2, 0, true, true, false),
        Err(Error::TryAgain(_))
    ));

    apply_meta_command(
        &mut snap,
        &MetaCommand::CommitSlotRangeOwner {
            slot_start: 0,
            slot_end: 4,
            new_group: 2,
        },
    );
    assert_eq!(
        snap.route_slot_for_test(2, 0, true, false, false)
            .expect("new owner"),
        2
    );
    assert_eq!(
        snap.route_slot_for_test(2, 3, true, false, false)
            .expect("new owner"),
        2
    );
}
