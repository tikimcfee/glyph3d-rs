#!/usr/bin/env python3
"""tools/fake-bus.py — stdlib-only fake rmuxai control.sock + stream.sock for wall smokes.

Speaks rmuxai's agent-wire NDJSON protocol over Unix domain sockets in `<bus_dir>`:
  - `<bus_dir>/control.sock`: `hello`, `events_subscribe`, `events_unsubscribe`, `focus_set`,
    `focus_clear`, and `rpc` (`view`, `transcript`, plus any other op).
  - `<bus_dir>/stream.sock`: `{"op":"dial","host":H,"service":"transcript-session/<id>"}`
    (or `transcript/<agent>`) +
    start cursor line, streaming frames from `--transcript-follow`.

Driven by the same fixture files the wall smokes write (`view.json`, `events.jsonl`,
`page-tail.jsonl`, `page-earlier.jsonl`, `follow.jsonl`). Modeled on
`crates/wall-agents/src/fake_bus.rs`.
"""

import argparse
import copy
import json
import os
import select
import signal
import socket
import sys
import threading
import time

HOST_SLICES = ("agents", "sessions", "friction", "history", "data", "usage", "practice", "roster")
CAPABILITIES = ["rpc", "events", "focus", "transcript", "events_unsubscribe", "practice", "roster"]


def read_json_file(path):
    if not path or not os.path.exists(path):
        return None
    for attempt in range(5):
        try:
            with open(path, "r", encoding="utf-8") as fh:
                return json.load(fh)
        except json.JSONDecodeError:
            if attempt == 4:
                raise
            time.sleep(0.01)
    return None


def read_jsonl_file(path):
    items = []
    if not path or not os.path.exists(path):
        return items
    with open(path, "r", encoding="utf-8") as fh:
        for raw in fh:
            line = raw.strip()
            if not line:
                continue
            try:
                items.append(json.loads(line))
            except json.JSONDecodeError:
                continue
    return items


def event_host(ev):
    kind = ev.get("kind", "")
    if kind == "connected":
        return ""
    if kind == "message":
        msg = ev.get("msg", "")
        if isinstance(msg, str) and ":" in msg:
            return msg.split(":", 1)[0]
        return ev.get("origin", "") or ""
    return ev.get("host", "") or ""


def view_for(raw_view, local_host, payload):
    if raw_view is None:
        view = {
            "at": "2026-12-04T00:00:00Z",
            "host": local_host,
            "hosts": [
                {
                    "host": local_host,
                    "reachable": True,
                    "agents": [],
                    "sessions": [],
                }
            ],
        }
    else:
        view = copy.deepcopy(raw_view)
    if not view.get("host"):
        view["host"] = local_host

    if not isinstance(payload, dict):
        payload = {}

    req_hosts = [h for h in (payload.get("hosts") or []) if isinstance(h, str)]
    local_only = bool(payload.get("local", False))
    departed = bool(payload.get("departed", False))
    only = [s for s in (payload.get("only") or []) if isinstance(s, str)]
    host_only = [s for s in HOST_SLICES if s in only]

    hosts_in = view.get("hosts") or []
    hosts_out = []
    for hv in hosts_in:
        hname = hv.get("host", "")
        if local_only and hname != local_host:
            continue
        if req_hosts and hname not in req_hosts:
            continue
        # `practice` and `roster` are opt-in: served only when `only` names them.
        if "practice" not in only:
            hv.pop("practice", None)
        if "roster" not in only:
            hv.pop("roster", None)
        if not departed and "agents" in hv and isinstance(hv["agents"], list):
            hv["agents"] = [a for a in hv["agents"] if a.get("live", False)]
        if only:
            if "agents" not in host_only:
                hv["agents"] = []
                hv["departed_omitted"] = 0
                hv["messages"] = []
            if "sessions" not in host_only:
                hv["sessions"] = []
                hv["sessions_omitted"] = 0
                hv["usage_pending"] = 0
            if "friction" not in host_only:
                hv["friction"] = []
            if "history" not in host_only:
                hv["history"] = []
            if "data" not in host_only:
                hv.pop("data", None)
            if "usage" not in host_only:
                hv.pop("llm_usage", None)
            hv["slices"] = list(host_only)
        hosts_out.append(hv)
    view["hosts"] = hosts_out

    if only:
        if "tasks" not in only:
            view["tasks"] = []
        if "decisions" not in only:
            view["decisions"] = []

    return view


def parse_transcript_fixture(path, fallback_session_path, view_doc, agent):
    frames = read_jsonl_file(path)
    session = {}
    events = []
    for obj in frames:
        if not isinstance(obj, dict):
            continue
        if obj.get("type") == "session":
            session = {k: v for k, v in obj.items() if k not in ("type", "cwd", "path")}
        else:
            ev = {k: v for k, v in obj.items() if k != "type"}
            events.append(ev)

    if not session and fallback_session_path:
        for obj in read_jsonl_file(fallback_session_path):
            if isinstance(obj, dict) and obj.get("type") == "session":
                session = {k: v for k, v in obj.items() if k not in ("type", "cwd", "path")}
                break

    size = int(session.get("size") or 0)
    if size <= 0 and isinstance(view_doc, dict):
        for hv in view_doc.get("hosts") or []:
            for s in hv.get("sessions") or []:
                if s.get("agent") == agent or (
                    session.get("session_id") and s.get("session_id") == session.get("session_id")
                ):
                    size = int(s.get("size") or 0)
                    if not session.get("session_id") and s.get("session_id"):
                        session["session_id"] = s["session_id"]
                    if not session.get("harness") and s.get("harness"):
                        session["harness"] = s["harness"]
                    break
            if size > 0:
                break
    if size <= 0:
        size = 4096
    session.setdefault("size", size)
    if agent and not session.get("agent_name"):
        session["agent_name"] = agent

    # Cursors as the bus serves them: the earliest line the page covers, and the last
    # non-provisional event a follow resumes after.
    ats = [e.get("at") for e in events if isinstance(e.get("at"), int)]
    first_at = min(ats) if ats else -1
    committed = [
        e
        for e in events
        if isinstance(e.get("at"), int)
        and not ((e.get("say") or {}).get("provisional") is True)
    ]
    last = max(committed, key=lambda e: (e["at"], e.get("seq", -1)), default=None)
    page = {
        "agent": agent,
        "session": session,
        "events": events,
        "from": -1,
        "first_at": first_at,
        "has_earlier": first_at > 0,
        "next_from": last["at"] if last else -1,
        "size": size,
        "eof": True,
        "scrubbed": True,
        "session_token": "fake-token",
    }
    if last and isinstance(last.get("seq"), int):
        page["next_seq"] = last["seq"]
    return page


def encode_line(obj):
    return (json.dumps(obj, separators=(",", ":")) + "\n").encode("utf-8")


def send_all(sock, write_lock, data):
    with write_lock:
        try:
            sock.sendall(data)
            return True
        except OSError:
            return False


class FakeBusServer:
    def __init__(self, args):
        self.bus_dir = os.path.abspath(args.bus_dir)
        self.control_path = os.path.join(self.bus_dir, "control.sock")
        self.stream_path = os.path.join(self.bus_dir, "stream.sock")
        self.ready_path = os.path.join(self.bus_dir, "ready")

        self.view_path = args.view
        self.events_path = args.events
        self.transcript_tail = args.transcript_tail
        self.transcript_earlier = args.transcript_earlier
        self.transcript_follow = args.transcript_follow
        self.down_flag = args.down_flag
        self.reject_focus_flag = args.reject_focus_flag
        self.hold_focus_flag = args.hold_focus_flag
        self.requests_log = args.requests_log
        self.focus_log = args.focus_log

        self.rpc_errors = {}
        for item in args.rpc_error or []:
            if "=" in item:
                k, v = item.split("=", 1)
                self.rpc_errors[k] = v

        self.local_host = args.host
        if not self.local_host:
            v = read_json_file(self.view_path)
            if isinstance(v, dict) and v.get("host"):
                self.local_host = str(v["host"])
            else:
                self.local_host = "smoke"

        self.lock = threading.Lock()
        self.stop_event = threading.Event()
        self.up = False
        self.instance_seq = 0
        self.bus_instance = ""
        self.host_ver = 1
        self.next_conn_id = 0
        self.listeners = []
        self.accept_threads = []
        self.conns = {}  # conn_id -> socket
        self.subscribers = {}  # conn_id -> (sock, write_lock, hosts_list)
        self.held_focus = []  # [(sock, write_lock, bytes)]

        # Start tailing events after any initial seed lines (e.g. `{"kind":"connected"}`).
        if self.events_path and os.path.exists(self.events_path):
            self.events_offset = os.path.getsize(self.events_path)
        else:
            self.events_offset = 0

    def log_jsonl(self, path, obj):
        if not path:
            return
        line = json.dumps(obj, separators=(",", ":")) + "\n"
        with open(path, "a", encoding="utf-8") as fh:
            fh.write(line)
            fh.flush()

    def record_request(self, obj):
        with self.lock:
            self.log_jsonl(self.requests_log, obj)

    def record_focus(self, obj):
        with self.lock:
            self.log_jsonl(self.focus_log, obj)

    def bind_socket(self, path):
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.bind(path)
        sock.listen(64)
        os.chmod(path, 0o600)
        sock.settimeout(0.1)
        return sock

    def come_up(self):
        os.makedirs(self.bus_dir, mode=0o700, exist_ok=True)
        os.chmod(self.bus_dir, 0o700)
        with self.lock:
            if self.up:
                return
            self.instance_seq += 1
            self.bus_instance = f"fake-{os.getpid()}-{self.instance_seq}"
            self.host_ver = 1
            self.up = True

        ctrl_sock = self.bind_socket(self.control_path)
        stream_sock = self.bind_socket(self.stream_path)
        with open(self.ready_path, "w", encoding="utf-8") as fh:
            fh.write(f"{os.getpid()}\n")

        t_ctrl = threading.Thread(
            target=self.accept_loop, args=(ctrl_sock, False), daemon=True
        )
        t_stream = threading.Thread(
            target=self.accept_loop, args=(stream_sock, True), daemon=True
        )
        with self.lock:
            self.listeners = [ctrl_sock, stream_sock]
            self.accept_threads = [t_ctrl, t_stream]
        t_ctrl.start()
        t_stream.start()

    def go_down(self):
        with self.lock:
            if not self.up:
                return
            self.up = False
            listeners = self.listeners
            self.listeners = []
            accept_threads = self.accept_threads
            self.accept_threads = []
            conns = list(self.conns.values())
            self.conns.clear()
            self.subscribers.clear()
            self.held_focus.clear()

        for path in (self.ready_path, self.control_path, self.stream_path):
            try:
                os.unlink(path)
            except FileNotFoundError:
                pass
        for s in listeners:
            try:
                s.close()
            except OSError:
                pass
        for c in conns:
            try:
                c.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                c.close()
            except OSError:
                pass
        for t in accept_threads:
            t.join(timeout=1.0)

    def accept_loop(self, listener, is_stream):
        while not self.stop_event.is_set():
            with self.lock:
                if not self.up:
                    return
            try:
                conn, _ = listener.accept()
            except socket.timeout:
                continue
            except OSError:
                return
            with self.lock:
                if not self.up:
                    try:
                        conn.close()
                    except OSError:
                        pass
                    return
                self.next_conn_id += 1
                cid = self.next_conn_id
                self.conns[cid] = conn
            target = self.serve_stream if is_stream else self.serve_control
            threading.Thread(target=target, args=(cid, conn), daemon=True).start()

    def serve_control(self, cid, conn):
        write_lock = threading.Lock()
        client_name = ""
        saw_hello = False
        buf = b""
        try:
            conn.settimeout(0.2)
            while not self.stop_event.is_set():
                with self.lock:
                    if not self.up:
                        break
                try:
                    chunk = conn.recv(65536)
                except socket.timeout:
                    continue
                except OSError:
                    break
                if not chunk:
                    break
                buf += chunk
                while b"\n" in buf:
                    raw_line, buf = buf.split(b"\n", 1)
                    line = raw_line.strip()
                    if not line:
                        continue
                    try:
                        req = json.loads(line.decode("utf-8"))
                    except (UnicodeDecodeError, json.JSONDecodeError):
                        continue
                    if not isinstance(req, dict):
                        continue
                    if req.get("op") == "hello":
                        saw_hello = True
                        client_name = str(req.get("client") or "")
                    self.handle_control_request(cid, conn, write_lock, req)
        finally:
            was_up = False
            with self.lock:
                was_up = self.up and not self.stop_event.is_set()
                self.subscribers.pop(cid, None)
                self.conns.pop(cid, None)
            try:
                conn.close()
            except OSError:
                pass
            if saw_hello and was_up:
                self.record_focus({"op": "disconnect", "client": client_name})

    def ok_reply(self, req_id, bus_instance, host_ver, data=None):
        resp = {
            "id": req_id,
            "ok": True,
            "bus_instance": bus_instance,
            "host_ver": host_ver,
        }
        if data is not None:
            resp["data"] = data
        return encode_line(resp)

    def err_reply(self, req_id, message):
        return encode_line({"id": req_id, "ok": False, "error": message})

    def handle_control_request(self, cid, conn, write_lock, req):
        req_id = req.get("id", 0)
        op = req.get("op", "")

        if op == "hello":
            with self.lock:
                bi = self.bus_instance
                hv = self.host_ver
                lh = self.local_host
                self.log_jsonl(
                    self.requests_log,
                    {"op": "hello", "client": req.get("client", "")},
                )
            data = {
                "local_host": lh,
                "bus_instance": bi,
                "host_ver": hv,
                "stream_socket": self.stream_path,
                "capabilities": CAPABILITIES,
            }
            send_all(conn, write_lock, self.ok_reply(req_id, bi, hv, data))
            return

        if op == "events_subscribe":
            hosts = [h for h in (req.get("hosts") or []) if isinstance(h, str)]
            with self.lock:
                self.subscribers[cid] = (conn, write_lock, hosts)
                bi = self.bus_instance
                hv = self.host_ver
                self.log_jsonl(
                    self.requests_log, {"op": "events_subscribe", "hosts": hosts}
                )
            send_all(conn, write_lock, self.ok_reply(req_id, bi, hv))
            connected = {
                "ev": "bus",
                "bus_instance": bi,
                "host_ver": hv,
                "kind": "connected",
                "reason": "start",
            }
            send_all(conn, write_lock, encode_line(connected))
            return

        if op == "events_unsubscribe":
            with self.lock:
                self.subscribers.pop(cid, None)
                bi = self.bus_instance
                hv = self.host_ver
                self.log_jsonl(self.requests_log, {"op": "events_unsubscribe"})
            send_all(conn, write_lock, self.ok_reply(req_id, bi, hv))
            return

        if op in ("focus_set", "focus_clear"):
            reject = bool(
                op == "focus_set"
                and self.reject_focus_flag
                and os.path.exists(self.reject_focus_flag)
            )
            hold = bool(
                self.hold_focus_flag and os.path.exists(self.hold_focus_flag)
            )
            rec = {k: v for k, v in req.items() if k != "id"}
            if reject:
                rec["rejected"] = True
            with self.lock:
                bi = self.bus_instance
                hv = self.host_ver
                self.log_jsonl(self.requests_log, rec)
                self.log_jsonl(self.focus_log, rec)
                if reject:
                    reply = self.err_reply(req_id, "focus rejected (smoke)")
                else:
                    reply = self.ok_reply(req_id, bi, hv)
                if hold:
                    self.held_focus.append((conn, write_lock, reply))
                    return
            send_all(conn, write_lock, reply)
            return

        if op == "rpc":
            target = str(req.get("target") or "")
            rpc = str(req.get("rpc") or "")
            payload = req.get("payload")
            if payload is None:
                payload = {}
            self.record_request(
                {"op": "rpc", "target": target, "rpc": rpc, "payload": payload}
            )
            with self.lock:
                bi = self.bus_instance
                hv = self.host_ver
                lh = self.local_host

            if rpc in self.rpc_errors:
                send_all(conn, write_lock, self.err_reply(req_id, self.rpc_errors[rpc]))
                return

            if rpc == "view":
                raw_view = read_json_file(self.view_path)
                data = view_for(raw_view, lh, payload)
                send_all(conn, write_lock, self.ok_reply(req_id, bi, hv, data))
                return

            if rpc == "transcript":
                agent = (
                    str(payload.get("agent") or payload.get("session_id") or "")
                    if isinstance(payload, dict)
                    else ""
                )
                until = payload.get("until") if isinstance(payload, dict) else None
                if (
                    until is not None
                    and isinstance(until, int)
                    and until >= 0
                    and self.transcript_earlier
                ):
                    src = self.transcript_earlier
                else:
                    src = self.transcript_tail
                if not src:
                    send_all(
                        conn,
                        write_lock,
                        self.err_reply(req_id, f'no transcript fixture for "{agent}"'),
                    )
                    return
                raw_view = read_json_file(self.view_path)
                data = parse_transcript_fixture(src, self.transcript_tail, raw_view, agent)
                send_all(conn, write_lock, self.ok_reply(req_id, bi, hv, data))
                return

            send_all(conn, write_lock, self.ok_reply(req_id, bi, hv))
            return

        send_all(conn, write_lock, self.err_reply(req_id, f"unknown op {op!r}"))

    def serve_stream(self, cid, conn):
        write_lock = threading.Lock()
        try:
            conn.settimeout(5.0)
            buf = b""

            def read_one_line():
                nonlocal buf
                while b"\n" not in buf:
                    chunk = conn.recv(65536)
                    if not chunk:
                        return None
                    buf += chunk
                raw, buf = buf.split(b"\n", 1)
                return raw.decode("utf-8", errors="replace").strip()

            first = read_one_line()
            if first is None:
                return
            try:
                req_obj = json.loads(first)
            except json.JSONDecodeError:
                req_obj = {}
            op = str(req_obj.get("op") or "")

            if op == "watch_links":
                if not send_all(conn, write_lock, encode_line({"ev": "bus", "up": True})):
                    return
                while not self.stop_event.is_set():
                    with self.lock:
                        if not self.up:
                            return
                    try:
                        r, _, _ = select.select([conn], [], [], 0.1)
                    except OSError:
                        return
                    if r:
                        try:
                            conn.settimeout(0.05)
                            if not conn.recv(1):
                                return
                        except (socket.timeout, OSError):
                            return
                return

            if op == "probe":
                send_all(conn, write_lock, encode_line({"ok": True}))
                return

            if op != "dial":
                send_all(
                    conn,
                    write_lock,
                    encode_line(
                        {"ok": False, "code": "bad_request", "message": f"unknown op {op!r}"}
                    ),
                )
                return

            host = str(req_obj.get("host") or "")
            service = str(req_obj.get("service") or "")
            if host and host != self.local_host:
                send_all(
                    conn,
                    write_lock,
                    encode_line(
                        {
                            "ok": False,
                            "code": "no_host",
                            "message": f"host {host} is not linked",
                        }
                    ),
                )
                return
            if not service.startswith(("transcript/", "transcript-session/")):
                send_all(
                    conn,
                    write_lock,
                    encode_line(
                        {"ok": False, "code": "not_found", "message": "no service"}
                    ),
                )
                return

            second = read_one_line()
            if second is None:
                return
            try:
                start_obj = json.loads(second)
            except json.JSONDecodeError:
                start_obj = {}

            agent = service.split("/", 1)[1]
            self.record_request(
                {
                    "op": "stream_dial",
                    "host": host,
                    "service": service,
                    "agent": agent,
                    "start": start_obj,
                }
            )
            if not send_all(conn, write_lock, encode_line({"ok": True})):
                return

            from_off = start_obj.get("from", -1)
            from_seq = start_obj.get("from_seq", -1)
            if not isinstance(from_off, int):
                from_off = -1
            if not isinstance(from_seq, int):
                from_seq = -1

            offset = 0
            while not self.stop_event.is_set():
                with self.lock:
                    if not self.up:
                        return
                # Detect peer close promptly.
                try:
                    r, _, _ = select.select([conn], [], [], 0.03)
                except OSError:
                    return
                if r:
                    try:
                        conn.settimeout(0.05)
                        peek = conn.recv(1)
                        if not peek:
                            return
                    except socket.timeout:
                        pass
                    except OSError:
                        return
                    finally:
                        try:
                            conn.settimeout(5.0)
                        except OSError:
                            pass

                if not self.transcript_follow or not os.path.exists(self.transcript_follow):
                    continue
                try:
                    size = os.path.getsize(self.transcript_follow)
                except OSError:
                    continue
                if size < offset:
                    offset = 0
                if size == offset:
                    continue

                with open(self.transcript_follow, "rb") as fh:
                    fh.seek(offset)
                    data = fh.read()
                last_nl = data.rfind(b"\n")
                if last_nl < 0:
                    continue
                chunk = data[: last_nl + 1]
                offset += len(chunk)
                for raw in chunk.splitlines():
                    line = raw.strip()
                    if not line:
                        continue
                    try:
                        obj = json.loads(line.decode("utf-8"))
                    except (UnicodeDecodeError, json.JSONDecodeError):
                        continue
                    if not isinstance(obj, dict):
                        continue
                    obj.setdefault("type", "event")
                    if obj.get("type") == "event" and from_off >= 0 and isinstance(
                        obj.get("at"), int
                    ):
                        at = obj["at"]
                        seq = obj.get("seq", -1)
                        if not isinstance(seq, int):
                            seq = -1
                        if from_seq >= 0:
                            if at < from_off or (at == from_off and seq <= from_seq):
                                continue
                        elif at <= from_off:
                            continue
                    if not send_all(conn, write_lock, encode_line(obj)):
                        return
        finally:
            with self.lock:
                self.conns.pop(cid, None)
            try:
                conn.close()
            except OSError:
                pass

    def poll_events_once(self):
        if not self.events_path or not os.path.exists(self.events_path):
            return
        try:
            size = os.path.getsize(self.events_path)
        except OSError:
            return
        if size < self.events_offset:
            self.events_offset = 0
        if size == self.events_offset:
            return
        with open(self.events_path, "rb") as fh:
            fh.seek(self.events_offset)
            data = fh.read()
        last_nl = data.rfind(b"\n")
        if last_nl < 0:
            return
        chunk = data[: last_nl + 1]
        self.events_offset += len(chunk)
        for raw in chunk.splitlines():
            line = raw.strip()
            if not line:
                continue
            try:
                obj = json.loads(line.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                continue
            if not isinstance(obj, dict):
                continue
            host = event_host(obj)
            with self.lock:
                if not self.up:
                    return
                self.host_ver += 1
                frame = dict(obj)
                frame["ev"] = "bus"
                frame["bus_instance"] = self.bus_instance
                frame["host_ver"] = self.host_ver
                if frame.get("kind") == "connected" and not frame.get("reason"):
                    frame["reason"] = "start"
                encoded = encode_line(frame)
                subs = [
                    (sock, wlock)
                    for sock, wlock, hosts in self.subscribers.values()
                    if not hosts or not host or host in hosts
                ]
            for sock, wlock in subs:
                send_all(sock, wlock, encoded)

    def flush_held_focus_if_released(self):
        if not self.hold_focus_flag or os.path.exists(self.hold_focus_flag):
            return
        with self.lock:
            if not self.held_focus:
                return
            held = self.held_focus
            self.held_focus = []
        for sock, wlock, reply in held:
            send_all(sock, wlock, reply)

    def run(self):
        is_down = bool(self.down_flag and os.path.exists(self.down_flag))
        if not is_down:
            self.come_up()
        while not self.stop_event.is_set():
            want_down = bool(self.down_flag and os.path.exists(self.down_flag))
            if want_down and not is_down:
                self.go_down()
                is_down = True
            elif not want_down and is_down:
                self.come_up()
                is_down = False
            if not is_down:
                self.poll_events_once()
                self.flush_held_focus_if_released()
            self.stop_event.wait(0.03)
        self.go_down()


def main():
    p = argparse.ArgumentParser(description="Fake rmuxai control.sock + stream.sock server")
    p.add_argument("--bus-dir", required=True, help="Directory to serve control.sock and stream.sock")
    p.add_argument("--host", default="", help="Local host name (default: view.json host or 'smoke')")
    p.add_argument("--view", default="", help="Path to ManageView JSON fixture (re-read per rpc view)")
    p.add_argument("--events", default="", help="Path to events.jsonl fixture (tailed for new lines)")
    p.add_argument("--transcript-tail", default="", help="Path to tail transcript JSONL fixture")
    p.add_argument("--transcript-earlier", default="", help="Path to earlier transcript JSONL fixture")
    p.add_argument("--transcript-follow", default="", help="Path to live transcript follow JSONL fixture")
    p.add_argument("--down-flag", default="", help="While this path exists, sockets are down")
    p.add_argument("--reject-focus-flag", default="", help="While this path exists, focus_set returns an error")
    p.add_argument("--hold-focus-flag", default="", help="While this path exists, focus replies are held")
    p.add_argument("--requests-log", default="", help="Append NDJSON request log here")
    p.add_argument("--focus-log", default="", help="Append NDJSON focus_set/focus_clear/disconnect log here")
    p.add_argument("--rpc-error", action="append", default=[], help="Configure RPC error as OP=MESSAGE")
    args = p.parse_args()

    srv = FakeBusServer(args)

    def handle_sig(_signum, _frame):
        srv.stop_event.set()

    signal.signal(signal.SIGTERM, handle_sig)
    signal.signal(signal.SIGINT, handle_sig)
    srv.run()


if __name__ == "__main__":
    main()
