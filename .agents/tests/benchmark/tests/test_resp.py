"""切片 1 TDD 测试: RESP2 编解码, 粘包/半包流式解析, Pipeline 与 MOVED 解析."""

from __future__ import annotations

from benchmark.resp import RespParser, encode_command, encode_pipeline, parse_moved_error


def test_encode_command_and_pipeline() -> None:
    assert encode_command("GET", "k1") == b"*2\r\n$3\r\nGET\r\n$2\r\nk1\r\n"
    pipe = encode_pipeline([("PING",), ("SET", b"a", b"1")])
    assert pipe == b"*1\r\n$4\r\nPING\r\n*3\r\n$3\r\nSET\r\n$1\r\na\r\n$1\r\n1\r\n"


def test_streaming_parser_handles_partial_and_coalesced_frames() -> None:
    parser = RespParser()
    stream = (
        b"+PONG\r\n"
        b"-ERR unknown\r\n"
        b":42\r\n"
        b"$5\r\nhello\r\n"
        b"$-1\r\n"
        b"*2\r\n$1\r\na\r\n:7\r\n"
    )
    # 逐 3 字节喂入模拟任意半包/粘包
    frames = []
    for i in range(0, len(stream), 3):
        parser.feed(stream[i : i + 3])
        while (item := parser.pop_reply()) is not None:
            frames.append(item)
    assert frames == [
        ("+", "PONG"),
        ("-", "ERR unknown"),
        (":", 42),
        ("$", b"hello"),
        ("$", None),
        ("*", [("$", b"a"), (":", 7)]),
    ]


def test_parse_moved_error() -> None:
    assert parse_moved_error("MOVED 1234 127.0.0.1:6380") == (1234, "127.0.0.1", 6380)
    assert parse_moved_error("ERR syntax error") is None
