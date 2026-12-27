#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""TURN 中继可用性探针（RFC 5389 STUN + RFC 5766 TURN，标准库实现）。

背景：2026-12 的一次验收里，一个早期版本的探针对 turn.jami.net 报出
「TURN Allocate 被静默丢弃」的错误结论。根因有两个（都已在本版修正）：
  1) 构造消息时只发了 20 字节头、没有把属性 body 拼上去 —— coturn 对截断
     消息不回任何响应（静默丢弃），而空 body 的 Binding 却能通，造成
     「服务器活着但 Allocate 死了」的假象；
  2) REQUESTED-TRANSPORT 属性类型写成了 0x0016，RFC 5766 §14.7 规定是
     0x0019（值 = 传输协议 + RFFU：UDP 为 [17,0,0,0]）。
正确流程（本脚本实现）：Binding 探活 → 匿名 Allocate 收 401 挑战（REALM +
NONCE）→ key = MD5(user:realm:pass) → 带 USERNAME/REALM/NONCE 与
MESSAGE-INTEGRITY（HMAC-SHA1，头部长度 +24）重发 Allocate → 成功响应里的
XOR-RELAYED-ADDRESS 即中继地址。

用法（无需第三方依赖）：
  python3 turn-probe.py turn:turn.jami.net:3478 --user ring --pass ring
  PIXIE_REMOTE_TURN_PASSWORD=ring python3 turn-probe.py turn:turn.jami.net:3478 --user ring
  python3 turn-probe.py turn:host:3478 --udp-only          # 只测 UDP
  python3 turn-probe.py turn:host:443 --tcp-only           # 只测 TCP
退出码：任一 transport Allocate 成功 = 0，全部失败 = 1。
凭据只在进程内使用，不打印、不落盘（401 响应里的 nonce/realm 只用于派生密钥）。
密码来源：--pass 优先；没给时读 PIXIE_REMOTE_TURN_PASSWORD 环境变量（shell
历史里少一条明文密码）；两者都没有按空密码（匿名探测，预期 401）。
"""

import argparse
import hashlib
import hmac
import os
import socket
import struct
import sys
import time

MAGIC = 0x2112A442

# STUN/TURN 消息与属性类型（本脚本用到的子集）
BINDING_REQ = 0x0001
ALLOCATE = 0x0003
ALLOCATE_OK = 0x0103
A_USERNAME = 0x0006
A_MESSAGE_INTEGRITY = 0x0008
A_ERROR_CODE = 0x0009
A_XOR_MAPPED = 0x0020
A_REALM = 0x0014
A_NONCE = 0x0015
A_REQUESTED_TRANSPORT = 0x0019  # RFC 5766 §14.7（不是 0x0016）
A_XOR_RELAYED = 0x0016  # RFC 5766 §12：0x0012=XOR-PEER 0x0016=XOR-RELAYED
# 0x0019=REQUESTED-TRANSPORT 0x0022=RESERVATION-TOKEN（別把 0x0016/0x0022 记反）


def attr(t: int, v: bytes) -> bytes:
    pad = (4 - len(v) % 4) % 4
    return struct.pack(">HH", t, len(v)) + v + b"\x00" * pad


def build(t: int, body: bytes, tid: bytes) -> bytes:
    # 关键修正 1：header 的长度字段之后必须真的把 body 拼进消息里
    return struct.pack(">HHI", t, len(body), MAGIC) + tid + body


def parse_attrs(body: bytes) -> dict:
    out = {}
    i = 0
    while i + 4 <= len(body):
        t, ln = struct.unpack(">HH", body[i : i + 4])
        out.setdefault(t, body[i + 4 : i + 4 + ln])
        i += 4 + ln + ((4 - ln % 4) % 4)
    return out


def error_code(v: bytes):
    # ERROR-CODE 值 = 21bit 保留 + 3bit class + 8bit number（401 = 0x04,0x01）
    if len(v) >= 4:
        return (v[2] & 0x07) * 100 + v[3], v[4:].decode("utf-8", "replace")
    return None, ""


def xor_addr(v: bytes) -> str:
    # v = [rsv(1), family(1), port(2), addr(4|16)]；family 0x01=IPv4 0x02=IPv6
    # （jami 对 IPv4 会话也可能回 IPv6 形态，family 必须真的去读）
    fam = v[1]
    port = struct.unpack(">H", v[2:4])[0] ^ (MAGIC >> 16)
    magic4 = struct.pack(">I", MAGIC)
    if fam == 0x02:
        raw = bytes(b ^ magic4[i % 4] for i, b in enumerate(v[4:20]))
        return "[%s]:%d" % (socket.inet_ntop(socket.AF_INET6, raw), port)
    ip = bytes(a ^ b for a, b in zip(v[4:8], magic4))
    return "%s:%d" % (socket.inet_ntoa(ip), port)


def add_integrity(raw: bytes, key: bytes) -> bytes:
    t, ln, _ = struct.unpack(">HHI", raw[:8])
    head = struct.pack(">HHI", t, ln + 24, MAGIC) + raw[8:20]
    mac = hmac.new(key, head + raw[20:], hashlib.sha1).digest()
    # 发送的头部长度必须 +24：MESSAGE-INTEGRITY 属性是消息的一部分，
    # 否则服务端按声明长度解析时整个属性被截掉（表现：再次 401 / 静默丢弃）
    return head + raw[20:] + attr(A_MESSAGE_INTEGRITY, mac)


def allocate_body() -> bytes:
    # 关键修正 2：REQUESTED-TRANSPORT = 0x0019，值 UDP=17 + 3 字节 RFFU
    return attr(A_REQUESTED_TRANSPORT, bytes([17, 0, 0, 0]))


def allocate_auth_body(user: str, realm: bytes, nonce: bytes) -> bytes:
    body = allocate_body()
    body += attr(A_USERNAME, user.encode())
    body += attr(A_REALM, realm)
    body += attr(A_NONCE, nonce)
    return body


def signed(body: bytes, tid: bytes, key: bytes) -> bytes:
    return add_integrity(build(ALLOCATE, body, tid), key)


def recv_match_udp(s: socket.socket, tid: bytes, timeout: float):
    end = time.time() + timeout
    while True:
        remain = end - time.time()
        if remain <= 0:
            raise TimeoutError("no response")
        s.settimeout(remain)
        data = s.recv(4096)
        t, ln, _, rtid = struct.unpack(">HHI12s", data[:20])
        if rtid == tid:
            return t, parse_attrs(data[20 : 20 + ln])


def recv_msg_tcp(s: socket.socket):
    head = b""
    while len(head) < 20:
        chunk = s.recv(20 - len(head))
        if not chunk:
            raise ConnectionError("closed")
        head += chunk
    t, ln, _, tid = struct.unpack(">HHI12s", head)
    body = b""
    while len(body) < ln:
        chunk = s.recv(ln - len(body))
        if not chunk:
            raise ConnectionError("closed")
        body += chunk
    return t, tid, parse_attrs(body)


def probe_transport(host, port, proto, user, password, timeout):
    """返回 dict: {binding_ms, err401_ms, allocate_ms, relayed, err}"""
    r = {"transport": proto, "binding_ms": None, "err401_ms": None,
         "allocate_ms": None, "relayed": None, "err": None}
    addr = (host, port)
    try:
        if proto == "udp":
            s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            # UDP 需先 connect 再 send（macOS 上未 connect 的 send 报 errno 39）
            s.connect(addr)
            send = s.send
            recv_match = lambda tid, to: recv_match_udp(s, tid, to)
        else:
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            t0 = time.time()
            s.settimeout(timeout)
            s.connect(addr)
            r["tcp_connect_ms"] = round((time.time() - t0) * 1000)
            send = s.sendall
            recv_match = lambda tid, to: (lambda m: (m[0], m[2]))(
                _recv_tcp_match(s, tid, to))

        t0 = time.time()
        tid = os.urandom(12)
        send(build(BINDING_REQ, b"", tid))
        _bt, battrs = recv_match(tid, timeout)
        r["binding_ms"] = round((time.time() - t0) * 1000)
        if A_XOR_MAPPED in battrs:
            r["mapped"] = xor_addr(battrs[A_XOR_MAPPED])

        t0 = time.time()
        tid = os.urandom(12)
        send(build(ALLOCATE, allocate_body(), tid))
        t1, a1 = recv_match(tid, timeout)
        r["err401_ms"] = round((time.time() - t0) * 1000)
        if t1 != 0x0113:  # Allocate Error（0x0111 是 Binding 的错误响应）
            r["err"] = "匿名 Allocate 未收到错误响应 (type=0x%04x)" % t1
            return r
        code, _reason = error_code(a1.get(A_ERROR_CODE, b""))
        realm, nonce = a1.get(A_REALM, b""), a1.get(A_NONCE, b"")
        if code != 401 or not realm or not nonce:
            r["err"] = "401 挑战缺 REALM/NONCE (code=%s)" % code
            return r

        key = hashlib.md5(("%s:%s:%s" % (user, realm.decode(), password))
                          .encode()).digest()
        t0 = time.time()
        tid = os.urandom(12)
        send(signed(allocate_auth_body(user, realm, nonce), tid, key))
        t2, a2 = recv_match(tid, timeout)
        r["allocate_ms"] = round((time.time() - t0) * 1000)
        if t2 == ALLOCATE_OK and A_XOR_RELAYED in a2:
            r["relayed"] = xor_addr(a2[A_XOR_RELAYED])
        elif t2 == 0x0113:
            code2, reason2 = error_code(a2.get(A_ERROR_CODE, b""))
            r["err"] = "认证后 Allocate 失败: %s %s" % (code2, reason2)
        else:
            r["err"] = "未收到 Allocate 成功 (type=0x%04x)" % t2
        s.close()
    except TimeoutError:
        r["err"] = "超时（静默丢弃）"
    except OSError as e:
        r["err"] = "网络层失败: %s" % e
    return r


def _recv_tcp_match(s, tid, timeout):
    end = time.time() + timeout
    while True:
        remain = end - time.time()
        if remain <= 0:
            raise TimeoutError("no response")
        s.settimeout(remain)
        m = recv_msg_tcp(s)
        if m[1] == tid:
            return m


def main():
    ap = argparse.ArgumentParser(description="TURN relay probe (RFC 5766)")
    ap.add_argument("urls", nargs="+", help="turn:host:port")
    ap.add_argument("--user", default="", help="TURN 用户名")
    ap.add_argument(
        "--pass",
        dest="password",
        default=None,
        help="TURN 密码（不给则读 PIXIE_REMOTE_TURN_PASSWORD 环境变量）",
    )
    ap.add_argument("--timeout", type=float, default=4.0)
    ap.add_argument("--udp-only", action="store_true")
    ap.add_argument("--tcp-only", action="store_true")
    args = ap.parse_args()
    if args.password is None:
        args.password = os.environ.get("PIXIE_REMOTE_TURN_PASSWORD", "")

    any_ok = False
    for u in args.urls:
        rest = u.split("turn:", 1)[-1]
        hp = rest.split("?")[0]
        host, _, p = hp.partition(":")
        port = int(p or 3478)
        protos = ["udp", "tcp"]
        if args.udp_only:
            protos = ["udp"]
        if args.tcp_only:
            protos = ["tcp"]
        for proto in protos:
            r = probe_transport(host, port, proto, args.user,
                                args.password, args.timeout)
            parts = ["turn:%s:%d/%s" % (host, port, proto)]
            if r.get("binding_ms") is not None:
                parts.append("binding=%dms" % r["binding_ms"])
                if r.get("mapped"):
                    parts.append("mapped=%s" % r["mapped"])
            if r.get("tcp_connect_ms") is not None:
                parts.append("connect=%dms" % r["tcp_connect_ms"])
            if r.get("err401_ms") is not None:
                parts.append("401=%dms" % r["err401_ms"])
            if r.get("allocate_ms") is not None:
                parts.append("allocate=%dms" % r["allocate_ms"])
            if r.get("relayed"):
                parts.append("relayed=%s" % r["relayed"])
            ok = bool(r["relayed"])
            any_ok = any_ok or ok
            parts.append("OK" if ok else ("FAIL: %s" % r["err"]))
            print("  ".join(parts))
    sys.exit(0 if any_ok else 1)


if __name__ == "__main__":
    main()
