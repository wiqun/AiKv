"""切片 2 TDD 测试: 对数微秒直方图与多进程非阻塞 LoadDriver."""

from __future__ import annotations

import socketserver
import threading

from benchmark.driver import DriverTarget, LoadSpec, PythonAsyncDriver
from benchmark.histogram import LogHistogram


class _MockRespHandler(socketserver.BaseRequestHandler):
    def handle(self) -> None:
        buf = bytearray()
        while True:
            chunk = self.request.recv(4096)
            if not chunk:
                break
            buf.extend(chunk)
            # 简单按 *N\r\n 命令边界计数并回包 +OK\r\n
            while buf:
                if not buf.startswith(b"*"):
                    buf.clear()
                    break
                nl = buf.find(b"\r\n")
                if nl == -1:
                    break
                argc = int(buf[1:nl])
                pos = nl + 2
                complete = True
                for _ in range(argc):
                    nl2 = buf.find(b"\r\n", pos)
                    if nl2 == -1:
                        complete = False
                        break
                    blen = int(buf[pos + 1 : nl2])
                    end = nl2 + 2 + blen + 2
                    if len(buf) < end:
                        complete = False
                        break
                    pos = end
                if not complete:
                    break
                del buf[:pos]
                self.request.sendall(b"+OK\r\n")


class _ThreadedTcpServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True


def test_log_histogram_merge_and_percentiles() -> None:
    h1 = LogHistogram()
    h2 = LogHistogram()
    for v in range(100, 1001, 100):
        h1.record_us(v)
    for v in range(1100, 2001, 100):
        h2.record_us(v)
    merged = LogHistogram.merge([h1, h2])
    assert merged.count == 20
    assert 900.0 <= merged.percentile(0.50) <= 1200.0
    assert merged.percentile(0.99) >= 1800.0
    assert merged.max_us == 2000


def test_python_async_driver_against_mock_tcp_server() -> None:
    with _ThreadedTcpServer(("127.0.0.1", 0), _MockRespHandler) as srv:
        port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            driver = PythonAsyncDriver()
            target = DriverTarget(endpoints=[("127.0.0.1", port)], is_cluster=False)
            spec = LoadSpec(
                cmd_template=("SET", "bench:k:{id}", "val"),
                clients=4,
                workers=2,
                pipeline=4,
                requests=200,
                keyspace=100,
            )
            res = driver.run(target, spec)
            assert res.ops >= 200
            assert res.errors == 0
            assert res.qps > 0
            assert isinstance(res.loadgen_saturated, bool)
        finally:
            srv.shutdown()
