"""PostgreSQL v3 and MySQL v10 wire-protocol clients over cloudflare:sockets + native startTls()."""

import asyncio
import struct
import js
from pyodide.ffi import to_js
from workers import import_from_javascript


def native(value):
    return to_js(value, dict_converter=js.Object.fromEntries)


class SocketTransport:
    """Async TCP + native cloudflare:sockets STARTTLS transport."""

    def __init__(self, host: str, port: int, secure_transport: str = "off"):
        sockets = import_from_javascript("cloudflare:sockets")
        self._socket = sockets.connect(
            native({"hostname": host, "port": port}),
            native({"secureTransport": secure_transport, "allowHalfOpen": False}),
        )
        self._writer = self._socket.writable.getWriter()
        self._reader = self._socket.readable.getReader()
        self._buf = bytearray()
        self._closed = False

    async def start_tls(self):
        """Upgrade an existing starttls-mode socket using workerd's native BoringSSL stack."""
        self._reader.releaseLock()
        self._writer.releaseLock()
        self._socket = self._socket.startTls()
        self._writer = self._socket.writable.getWriter()
        self._reader = self._socket.readable.getReader()
        self._buf.clear()

    async def write_all(self, data: bytes):
        if not data:
            return
        arr = js.Uint8Array.new(len(data))
        arr.assign(memoryview(data))
        await self._writer.write(arr)

    async def read_exact(self, n: int) -> bytes:
        while len(self._buf) < n:
            part = await self._reader.read()
            if part.done:
                raise EOFError("remote peer closed socket")
            self._buf.extend(bytes(part.value.to_bytes()))
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out

    async def close(self):
        if self._closed:
            return
        self._closed = True
        try:
            await asyncio.wait_for(self._reader.cancel(), timeout=0.5)
        except Exception:
            pass
        try:
            self._reader.releaseLock()
        except Exception:
            pass
        try:
            await asyncio.wait_for(self._writer.close(), timeout=0.5)
        except Exception:
            try:
                await asyncio.wait_for(self._writer.abort(), timeout=0.5)
            except Exception:
                pass
        try:
            self._writer.releaseLock()
        except Exception:
            pass
        try:
            await asyncio.wait_for(self._socket.close(), timeout=0.5)
        except Exception:
            pass
        try:
            await asyncio.wait_for(self._socket.closed, timeout=0.5)
        except Exception:
            pass


class PgClient:
    """Minimal PostgreSQL v3.0 wire protocol client with STARTTLS + Extended Query."""

    def __init__(self, transport: SocketTransport):
        self.t = transport

    async def connect(self, use_starttls: bool):
        if use_starttls:
            await self.t.write_all(struct.pack("!II", 8, 80877103))
            reply = await self.t.read_exact(1)
            if reply != b"S":
                raise RuntimeError(f"PostgreSQL server rejected SSLRequest: {reply!r}")
            await self.t.start_tls()
        params = b"user\x00open_compute\x00database\x00open_compute\x00\x00"
        body = struct.pack("!I", 196608) + params
        await self.t.write_all(struct.pack("!I", len(body) + 4) + body)
        while True:
            msg_type, payload = await self._read_msg()
            if msg_type == b"R":
                auth = struct.unpack("!I", payload[:4])[0]
                if auth != 0:
                    raise RuntimeError(f"Unsupported PG auth code {auth}")
            elif msg_type == b"Z":
                return
            elif msg_type == b"E":
                raise RuntimeError(f"PostgreSQL error: {payload!r}")

    async def _read_msg(self):
        hdr = await self.t.read_exact(5)
        msg_type = hdr[:1]
        length = struct.unpack("!I", hdr[1:5])[0]
        payload = await self.t.read_exact(length - 4) if length > 4 else b""
        return msg_type, payload

    async def _send_msg(self, msg_type: bytes, payload: bytes):
        await self.t.write_all(msg_type + struct.pack("!I", len(payload) + 4) + payload)

    async def query(self, sql: str, params: list[str] | None = None) -> list[list[str | None]]:
        params = params or []
        parse_payload = b"\x00" + sql.encode() + b"\x00" + struct.pack("!H", 0)
        bind_parts = [b"\x00\x00", struct.pack("!HH", 0, len(params))]
        for p in params:
            raw = p.encode()
            bind_parts.append(struct.pack("!I", len(raw)) + raw)
        bind_parts.append(struct.pack("!H", 0))
        await self._send_msg(b"P", parse_payload)
        await self._send_msg(b"B", b"".join(bind_parts))
        await self._send_msg(b"E", b"\x00" + struct.pack("!I", 0))
        await self._send_msg(b"S", b"")

        rows = []
        error = None
        while True:
            msg_type, payload = await self._read_msg()
            if msg_type == b"D":
                ncols = struct.unpack("!H", payload[:2])[0]
                pos = 2
                row = []
                for _ in range(ncols):
                    flen = struct.unpack("!i", payload[pos:pos + 4])[0]
                    pos += 4
                    if flen < 0:
                        row.append(None)
                    else:
                        row.append(payload[pos:pos + flen].decode())
                        pos += flen
                rows.append(row)
            elif msg_type == b"E":
                error = payload.decode(errors="replace")
            elif msg_type == b"Z":
                if error is not None:
                    raise RuntimeError(f"PostgreSQL query error: {error}")
                return rows

    async def close(self):
        try:
            await self._send_msg(b"X", b"")
        except Exception:
            pass
        await self.t.close()


def _mysql_lenenc_bytes(data: bytes) -> bytes:
    n = len(data)
    if n < 251:
        return bytes([n]) + data
    return b"\xfc" + struct.pack("<H", n) + data


def _mysql_read_lenenc(buf: bytes, pos: int):
    first = buf[pos]
    pos += 1
    if first < 251:
        return first, pos
    if first == 0xFC:
        return struct.unpack_from("<H", buf, pos)[0], pos + 2
    raise RuntimeError(f"Unsupported MySQL lenenc prefix {first}")


class MySqlClient:
    """Minimal MySQL v10 wire protocol client with CLIENT_SSL + Prepared Statements."""

    CLIENT_FLAGS = 0x00000200 | 0x00008000 | 0x00000800 | 0x00000008

    def __init__(self, transport: SocketTransport):
        self.t = transport

    async def _read_packet(self):
        hdr = await self.t.read_exact(4)
        length = hdr[0] | (hdr[1] << 8) | (hdr[2] << 16)
        seq = hdr[3]
        payload = await self.t.read_exact(length) if length else b""
        return seq, payload

    async def _write_packet(self, seq: int, payload: bytes):
        n = len(payload)
        hdr = bytes([n & 0xFF, (n >> 8) & 0xFF, (n >> 16) & 0xFF, seq & 0xFF])
        await self.t.write_all(hdr + payload)

    async def connect(self, use_starttls: bool):
        seq, handshake = await self._read_packet()
        if not handshake or handshake[0] != 10:
            raise RuntimeError("Invalid MySQL v10 handshake")
        flags = self.CLIENT_FLAGS if use_starttls else (self.CLIENT_FLAGS & ~0x00000800)
        if use_starttls:
            ssl_req = struct.pack("<II", flags, 1 << 24) + bytes([45]) + (b"\x00" * 23)
            await self._write_packet(seq + 1, ssl_req)
            await self.t.start_tls()
            next_seq = seq + 2
        else:
            next_seq = seq + 1
        resp = (
            struct.pack("<II", flags, 1 << 24)
            + bytes([45])
            + (b"\x00" * 23)
            + b"open_compute\x00\x00open_compute\x00"
        )
        await self._write_packet(next_seq, resp)
        _, ok = await self._read_packet()
        if not ok or ok[0] != 0x00:
            raise RuntimeError(f"MySQL auth failed: {ok!r}")

    async def _read_resultset(self) -> list[list[str | None]]:
        _, first = await self._read_packet()
        if first[0] == 0x00:
            return []
        if first[0] == 0xFF:
            raise RuntimeError(f"MySQL error: {first[3:].decode(errors='replace')}")
        col_count = first[0]
        for _ in range(col_count):
            await self._read_packet()
        _, eof = await self._read_packet()
        assert eof[0] == 0xFE
        rows = []
        while True:
            _, pkt = await self._read_packet()
            if pkt[0] == 0xFE and len(pkt) < 9:
                return rows
            if pkt[0] == 0xFF:
                raise RuntimeError(f"MySQL row error: {pkt[3:].decode(errors='replace')}")
            pos = 0
            row = []
            for _ in range(col_count):
                if pkt[pos] == 0xFB:
                    row.append(None)
                    pos += 1
                else:
                    length, pos = _mysql_read_lenenc(pkt, pos)
                    row.append(pkt[pos:pos + length].decode())
                    pos += length
            rows.append(row)

    async def query(self, sql: str) -> list[list[str | None]]:
        await self._write_packet(0, b"\x03" + sql.encode())
        return await self._read_resultset()

    async def execute_prepared(self, sql: str, params: list[str]) -> list[list[str | None]]:
        await self._write_packet(0, b"\x16" + sql.encode())
        _, prep = await self._read_packet()
        if not prep or prep[0] != 0x00:
            raise RuntimeError(f"MySQL prepare failed: {prep!r}")
        stmt_id, num_cols, num_params = struct.unpack_from("<IHH", prep, 1)
        for _ in range(num_params):
            await self._read_packet()
        if num_params:
            await self._read_packet()
        for _ in range(num_cols):
            await self._read_packet()
        if num_cols:
            await self._read_packet()

        null_bitmap = bytes((len(params) + 7) // 8)
        types = b"".join(struct.pack("<H", 0x00FE) for _ in params)
        values = b"".join(_mysql_lenenc_bytes(p.encode()) for p in params)
        exec_payload = (
            b"\x17"
            + struct.pack("<IBI", stmt_id, 0, 1)
            + null_bitmap
            + (b"\x01" + types + values if params else b"")
        )
        await self._write_packet(0, exec_payload)
        rows = await self._read_resultset()
        await self._write_packet(0, b"\x19" + struct.pack("<I", stmt_id))
        return rows

    async def close(self):
        try:
            await self._write_packet(0, b"\x01")
        except Exception:
            pass
        await self.t.close()


async def run_db_case(payload: dict) -> dict:
    engine = payload["engine"]
    case = payload["case"]
    host = payload["host"]
    port = int(payload["port"])

    if case == "native_untrusted_tls":
        sockets = import_from_javascript("cloudflare:sockets")
        sock = sockets.connect(
            native({"hostname": host, "port": port}),
            native({"secureTransport": "on"}),
        )
        writer = None
        reader = None
        try:
            await sock.opened
            writer = sock.writable.getWriter()
            await writer.write(js.Uint8Array.new(1))
            reader = sock.readable.getReader()
            await reader.read()
            return {"rejected": False}
        except Exception as exc:
            return {"rejected": True, "error": str(exc)}
        finally:
            if reader is not None:
                try:
                    await asyncio.wait_for(reader.cancel(), timeout=0.5)
                except Exception:
                    pass
                try:
                    reader.releaseLock()
                except Exception:
                    pass
            if writer is not None:
                try:
                    writer.releaseLock()
                except Exception:
                    pass
            try:
                await asyncio.wait_for(sock.close(), timeout=0.5)
            except Exception:
                pass

    use_starttls = case in ("starttls_wrong_hostname", "starttls_untrusted_cert")
    transport = SocketTransport(
        host,
        port,
        secure_transport="starttls" if use_starttls else "off",
    )
    client = PgClient(transport) if engine == "postgres" else MySqlClient(transport)
    try:
        if use_starttls:
            try:
                await client.connect(use_starttls=True)
                return {"rejected": False}
            except Exception as exc:
                return {
                    "rejected": True,
                    "errorType": type(exc).__name__,
                    "reason": str(exc),
                }

        if case == "refused":
            try:
                await client.connect(use_starttls=False)
                return {"refused": False}
            except Exception as exc:
                return {"refused": True, "errorType": type(exc).__name__, "error": str(exc)}

        await client.connect(use_starttls=False)

        if case == "tx_and_params":
            await client.query("BEGIN")
            if engine == "postgres":
                inserted = await client.query(
                    "INSERT INTO items(k, v) VALUES($1, $2)",
                    [payload["commitKey"], payload["commitVal"]],
                )
                await client.query("COMMIT")
                await client.query("BEGIN")
                await client.query(
                    "INSERT INTO items(k, v) VALUES($1, $2)",
                    [payload["rollbackKey"], "should-not-persist"],
                )
                await client.query("ROLLBACK")
                rows = await client.query("SELECT k, v FROM items ORDER BY k")
            else:
                inserted = await client.execute_prepared(
                    "INSERT INTO items(k, v) VALUES(?, ?)",
                    [payload["commitKey"], payload["commitVal"]],
                )
                await client.query("COMMIT")
                await client.query("BEGIN")
                await client.execute_prepared(
                    "INSERT INTO items(k, v) VALUES(?, ?)",
                    [payload["rollbackKey"], "should-not-persist"],
                )
                await client.query("ROLLBACK")
                rows = await client.query("SELECT k, v FROM items ORDER BY k")
            return {"ok": True, "inserted": len(inserted), "rows": rows}

        if case == "timeout":
            try:
                await asyncio.wait_for(client.query("DELAY 1500"), timeout=0.2)
                return {"timedOut": False}
            except asyncio.TimeoutError:
                return {"timedOut": True}

        if case == "cancel":
            task = asyncio.create_task(client.query("DELAY 1500"))
            await asyncio.sleep(0.05)
            task.cancel()
            cancelled = False
            try:
                await task
            except asyncio.CancelledError:
                cancelled = True
            return {"cancelled": cancelled}

        rows = await client.query("SELECT k, v FROM items ORDER BY k")
        return {"ok": True, "rows": rows}
    finally:
        await client.close()
