#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Fake RDP server for tests/password_retry.rs: a server, or a network attacker answering
for one, that lets the client start NLA, drops the connection, and offers only TLS when
FreeRDP connects again by itself.

    fake_rdp_server.py CERT.pem KEY.pem [tls|nla]

The last argument is what the retry offers: TLS only (the default), or NLA again.
Prints "port N" once listening, then one line per connection:
  first: nla      the client sent its first CredSSP message (it had the password for NLA)
  second: closed  on the retry, the client stopped before TLS (it asked, and was told no)
  second: tls     on the retry, the client went on to TLS without asking
  second: nla     on the retry (offering NLA), the client sent its first CredSSP message
  second: none    there was no retry
"""

import socket
import ssl
import sys

PROTOCOL_SSL = 0x1
PROTOCOL_HYBRID = 0x2


def recv_exact(conn, n):
    data = b""
    while len(data) < n:
        chunk = conn.recv(n - len(data))
        if not chunk:
            raise EOFError("connection closed")
        data += chunk
    return data


def read_tpkt(conn):
    header = recv_exact(conn, 4)
    if header[0] != 3:
        raise ValueError("not a TPKT")
    return header + recv_exact(conn, int.from_bytes(header[2:4], "big") - 4)


def connection_confirm(protocol):
    """X.224 Connection Confirm with an RDP Negotiation Response selecting `protocol`."""
    neg = bytes([0x02, 0x00]) + (8).to_bytes(2, "little") + protocol.to_bytes(4, "little")
    x224 = bytes([6 + len(neg), 0xD0, 0, 0, 0x12, 0x34, 0]) + neg
    return bytes([3, 0]) + (4 + len(x224)).to_bytes(2, "big") + x224


def main():
    cert, key = sys.argv[1], sys.argv[2]
    retry = sys.argv[3] if len(sys.argv) > 3 else "tls"
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.minimum_version = ssl.TLSVersion.TLSv1_2
    tls.load_cert_chain(cert, key)

    server = socket.create_server(("127.0.0.1", 0))
    server.settimeout(30)
    print(f"port {server.getsockname()[1]}", flush=True)

    # First attempt: NLA. Once the client has sent its first CredSSP message (FreeRDP
    # asked for the password before building it), drop the connection.
    conn, _ = server.accept()
    conn.settimeout(30)
    read_tpkt(conn)
    conn.sendall(connection_confirm(PROTOCOL_HYBRID))
    with tls.wrap_socket(conn, server_side=True) as s:
        data = s.recv(4096)
        print("first: nla" if data[:1] == b"\x30" else "first: other", flush=True)
        s.shutdown(socket.SHUT_RDWR)

    # FreeRDP's retry: offer TLS only. FreeRDP asks for credentials for TLS before the
    # TLS handshake, so whether the client starts one after the confirm tells. (A
    # client that stops may still send a TPKT, its disconnect, which isn't TLS.)
    try:
        conn, _ = server.accept()
    except TimeoutError:
        print("second: none", flush=True)
        return
    conn.settimeout(20)
    if retry == "nla":
        read_tpkt(conn)
        conn.sendall(connection_confirm(PROTOCOL_HYBRID))
        try:
            with tls.wrap_socket(conn, server_side=True) as s:
                data = s.recv(4096)
        except (OSError, ssl.SSLError):
            data = b""
        print("second: nla" if data[:1] == b"\x30" else "second: closed", flush=True)
        return
    with conn:
        read_tpkt(conn)
        conn.sendall(connection_confirm(PROTOCOL_SSL))
        try:
            data = conn.recv(1)
        except (TimeoutError, ConnectionResetError):
            data = b""
        # 0x16: a TLS handshake record, the ClientHello.
        print("second: tls" if data == b"\x16" else "second: closed", flush=True)


if __name__ == "__main__":
    main()
