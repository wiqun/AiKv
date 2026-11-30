"""BIZ-DOC: 文档型 JSON 存储, JSONPath 投影, 乐观锁与同槽原子事务测试."""

from __future__ import annotations

import json
import time

import pytest
import redis

from common.client import CaseNamespace, TargetContext


def _unwrap_doc(raw: object) -> dict:
    """将服务端返回的单元素 JSON 数组包装解包为字典."""
    text = raw.decode("utf-8") if isinstance(raw, bytes) else str(raw)
    parsed = json.loads(text)
    if isinstance(parsed, list):
        return parsed[0]
    return parsed


@pytest.mark.biz_doc
def test_biz_doc_01_crud_xe_nn_and_ttl(target: TargetContext, ns: CaseNamespace) -> None:
    """BIZ-DOC-01: JSON.SET 的 XE/NN 互斥参数与文档级 TTL 过期契约."""
    key = ns.k("doc")
    missing = ns.k("missing")
    doc1 = json.dumps([{"Id": 1, "Name": "alpha", "Version": 1}])
    doc2 = json.dumps([{"Id": 1, "Name": "beta", "Version": 2}])

    assert target.client.execute_command("JSON.SET", key, "$", doc1, "0", "XE") == "OK"
    with pytest.raises(redis.ResponseError):
        target.client.execute_command("JSON.SET", key, "$", doc2, "0", "XE")
    assert _unwrap_doc(target.client.execute_command("JSON.GET", key, "$[*]"))["Name"] == "alpha"

    assert target.client.execute_command("JSON.SET", key, "$", doc2, "2", "NN") == "OK"
    assert _unwrap_doc(target.client.execute_command("JSON.GET", key, "$[*]"))["Name"] == "beta"
    assert int(target.client.ttl(key)) > 0

    assert target.client.execute_command("JSON.SET", missing, "$", doc1, "0", "NN") is None
    assert target.client.exists(missing) == 0

    time.sleep(2.3)
    assert target.client.execute_command("JSON.GET", key, "$[*]") is None


@pytest.mark.biz_doc
def test_biz_doc_02_jsonpath_projection_and_inplace_mutations(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-DOC-02: JSONPath 多字段投影读取与 NUMINCRBY / ARRAPPEND / DEL 原地修改."""
    key = ns.k("proj")
    payload = json.dumps([{"Name": "item", "Score": 10, "Tags": ["a"], "Secret": "hide"}])
    target.client.execute_command("JSON.SET", key, "$", payload, "0")

    target.client.execute_command("JSON.NUMINCRBY", key, "$[*].Score", "5")
    target.client.execute_command("JSON.NUMINCRBY", key, "$[*].Score", "-2")
    target.client.execute_command("JSON.ARRAPPEND", key, "$[*].Tags", '"b"', '"c"')

    projected = target.client.execute_command("JSON.GET", key, "$[*]['Name','Score','Tags']")
    text = projected.decode("utf-8") if isinstance(projected, bytes) else str(projected)
    assert "item" in text and "13" in text and "Secret" not in text

    full = _unwrap_doc(target.client.execute_command("JSON.GET", key, "$[*]"))
    assert full["Score"] == 13
    assert full["Tags"] == ["a", "b", "c"]

    target.client.execute_command("JSON.DEL", key, "$[*].Secret")
    after_del_field = _unwrap_doc(target.client.execute_command("JSON.GET", key, "$[*]"))
    assert "Secret" not in after_del_field

    target.client.execute_command("JSON.DEL", key, "$")
    assert target.client.exists(key) == 0


@pytest.mark.biz_doc
def test_biz_doc_03_version_optimistic_lock_update(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-DOC-03: 基于 Version 条件路径的 JSON.UPDATE 乐观锁与 NN/空标志行为."""
    key = ns.k("ver")
    doc = json.dumps([{"Id": 100, "Status": "draft", "Version": 1}])
    target.client.execute_command("JSON.SET", key, "$", doc, "0")

    res = target.client.execute_command(
        "JSON.UPDATE",
        key,
        "$[*][?(@.Version==1)]",
        "$[*].Status",
        '"active"',
        "$[*].Version",
        "2",
        "",
    )
    assert res == "OK"
    assert _unwrap_doc(target.client.execute_command("JSON.GET", key, "$[*]")) == {
        "Id": 100,
        "Status": "active",
        "Version": 2,
    }

    with pytest.raises(redis.ResponseError):
        target.client.execute_command(
            "JSON.UPDATE",
            key,
            "$[*][?(@.Version==1)]",
            "$[*].Status",
            '"stale"',
            "$[*].Version",
            "3",
            "",
        )

    noop = target.client.execute_command(
        "JSON.UPDATE",
        key,
        "$[*][?(@.Version==1)]",
        "$[*].Status",
        '"stale"',
        "$[*].Version",
        "3",
        "NN",
    )
    assert noop == "OK"
    assert _unwrap_doc(target.client.execute_command("JSON.GET", key, "$[*]"))["Version"] == 2


@pytest.mark.biz_doc
def test_biz_doc_04_atom_exec_multi_doc_commit_and_rollback(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-DOC-04: ATOM.EXEC 同槽多文档原子提交与条件失败整体回滚."""
    k1 = ns.k("docA")
    k2 = ns.k("docB")
    target.client.execute_command("JSON.SET", k1, "$", json.dumps([{"Version": 1, "Val": 10}]), "0")
    target.client.execute_command("JSON.SET", k2, "$", json.dumps([{"Version": 1, "Val": 20}]), "0")

    ok_batch = json.dumps([
        ["JSON.UPDATE", k1, "$[*][?(@.Version==1)]", "$[*].Val", "11", "$[*].Version", "2", ""],
        ["JSON.UPDATE", k2, "$[*][?(@.Version==1)]", "$[*].Val", "21", "$[*].Version", "2", ""],
    ])
    target.client.execute_command("ATOM.EXEC", ok_batch)
    assert _unwrap_doc(target.client.execute_command("JSON.GET", k1, "$[*]"))["Val"] == 11
    assert _unwrap_doc(target.client.execute_command("JSON.GET", k2, "$[*]"))["Val"] == 21

    fail_batch = json.dumps([
        ["JSON.UPDATE", k1, "$[*][?(@.Version==2)]", "$[*].Val", "99", "$[*].Version", "3", ""],
        ["JSON.UPDATE", k2, "$[*][?(@.Version==99)]", "$[*].Val", "99", "$[*].Version", "3", ""],
    ])
    with pytest.raises(redis.ResponseError):
        target.client.execute_command("ATOM.EXEC", fail_batch)

    assert _unwrap_doc(target.client.execute_command("JSON.GET", k1, "$[*]")) == {"Version": 2, "Val": 11}
    assert _unwrap_doc(target.client.execute_command("JSON.GET", k2, "$[*]")) == {"Version": 2, "Val": 21}


@pytest.mark.biz_doc
def test_biz_doc_05_atom_exec_rejects_duplicate_key_and_json_mset(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-DOC-05: ATOM.EXEC 拒绝同键多次操作校验与 JSON.MSET/MGET 批量读写."""
    k1 = ns.k("m1")
    k2 = ns.k("m2")
    assert target.client.execute_command(
        "JSON.MSET",
        k1,
        "$",
        json.dumps([{"Name": "one", "Version": 1}]),
        k2,
        "$",
        json.dumps([{"Name": "two", "Version": 1}]),
    ) == "OK"

    vals = target.client.execute_command("JSON.MGET", k1, k2, "$[*].Name")
    assert len(vals) == 2
    assert "one" in str(vals[0]) and "two" in str(vals[1])

    dup_batch = json.dumps([
        ["JSON.NUMINCRBY", k1, "$[*].Version", "1"],
        ["JSON.NUMINCRBY", k1, "$[*].Version", "2"],
    ])
    with pytest.raises(redis.ResponseError):
        target.client.execute_command("ATOM.EXEC", dup_batch)
    assert _unwrap_doc(target.client.execute_command("JSON.GET", k1, "$[*]"))["Version"] == 1
