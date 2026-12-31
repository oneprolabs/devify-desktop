#!/usr/bin/env python3
"""#208 signed macOS Dev acceptance and process measurements, not server E2E.

Adapted from the prior #208 fixture.py (plaintext synthetic WA/WX schemas and
loopback routes). No external dependency, fixture import, app install, UI driver,
production state, build, or Git writes. Only the synthetic server knows bodies.
"""
import argparse
import base64
import contextlib
import datetime as dt
import hashlib
import io
import json
import os
from pathlib import Path
import plistlib
import re
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import zipfile
from collections import Counter
from email import policy
from email.parser import BytesParser
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit, parse_qs


DEV = 'local.wechat.devifybridge.dev'
ACCOUNTS = {'whatsapp': '10000000208@s.whatsapp.net', 'wechat': 'wxid_synthetic208'}
SPACE, DEVICE, USER = 'fixture-space', 'fixture-device', 207208
EPOCH = 978307200  # WhatsApp Core Data epoch.
WEEK = 7 * 86400
SIZES = (100, 1000, 1001, 5000, 10000, 30000)
STAMP = '%Y-%m-%dT%H:%M:%SZ'


class FixtureError(Exception):
    pass


class NativeExit(FixtureError):
    pass


def require(ok, reason):
    if not ok:
        raise FixtureError(reason)


def digest(path):
    sha = hashlib.sha256()
    with path.open('rb') as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b''):
            sha.update(chunk)
    return sha.hexdigest()


def utc(at=None):
    return dt.datetime.fromtimestamp(time.time() if at is None else at, dt.timezone.utc).strftime(STAMP)


def timestamp(value):
    return dt.datetime.fromisoformat(value.replace('Z', '+00:00')).timestamp() if value else 0


def report(path, payload):
    scratch = path.with_suffix('.tmp')
    scratch.write_text(json.dumps(payload, indent=2, sort_keys=True) + '\n')
    scratch.replace(path)


def request_owner(base, kind):
    return dict(base_url=base, space_id=SPACE, device_id=DEVICE, user_id=USER, account_id=ACCOUNTS[kind])


class LocalServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(('127.0.0.1', 0), Handler)
        self.base = f'http://127.0.0.1:{self.server_port}'
        identity = json.dumps(dict(user_id=USER, exp=int(time.time()) + 86400, device_id=DEVICE))
        self.token = 'fixture.' + base64.urlsafe_b64encode(identity.encode()).decode().rstrip('=') + '.local-fixture'
        self.lock = threading.Lock()
        self.counts = Counter()
        self.batches = {}
        self.allowed = {}
        self.config_revisions = {account: 1 for account in ACCOUNTS.values()}
        self.config_receipts = {}
        self.expected = {k: {} for k in ACCOUNTS}  # {(chat, local_id): timestamp}
        self.prior = {k: {} for k in ACCOUNTS}  # Already confirmed boundary rows.
        self.seen = {k: {} for k in ACCOUNTS}
        self.ingested = {k: set() for k in ACCOUNTS}
        self.hold_completion = False
        self.withheld = threading.Event()
        self.release = threading.Event()
        self.thread = threading.Thread(target=self.serve_forever, daemon=True)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.release.set()
        self.shutdown()
        self.server_close()
        self.thread.join()

    def handle_error(self, *_):
        with self.lock:
            self.counts['handler_error'] += 1

    def snapshot(self):
        with self.lock:
            return dict(self.counts), {k: set(ids) for k, ids in self.ingested.items()}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def handle_request(self):
        s = self.server
        if self.headers.get('Authorization') != f'Bearer {s.token}':
            self.reply(401)
            return
        try:
            length = int(self.headers.get('Content-Length', 0))
            require(0 <= length <= 16 * 1024 * 1024, 'body limit')
            body = self.rfile.read(length)
            with s.lock:
                s.counts['http'] += 1
                status, data = self.route(urlsplit(self.path).path.rstrip('/'), body)
        except (FixtureError, KeyError, TypeError, ValueError, zipfile.BadZipFile, StopIteration) as exc:
            with s.lock:
                s.counts['rejected_contract'] += 1
                if isinstance(exc, FixtureError):
                    s.counts[f'rejection: {exc}'] += 1  # Only fixed diagnostic labels.
            self.reply(422)
            return
        if status == 0:
            # The service has committed, but this client's completion request never gets a reply.
            s.withheld.set()
            s.release.wait(45)
            self.close_connection = True
            return
        self.reply(status, data)

    def reply(self, status, data=None):
        payload = json.dumps(dict(data=data)).encode()
        try:
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def route(self, path, body):
        s, method = self.server, self.command
        space_path = f'/api/v1/spaces/{SPACE}'
        device = dict(device_id=DEVICE, status='active', label='Synthetic fixture')
        if path == '/api/v1/spaces':
            return 200, dict(list=[dict(id=SPACE, name='Synthetic #208', kind='personal', status='active', role='owner')])
        if path == '/api/v1/auth/user':
            s.counts['identity'] += 1
            return 200, dict(id=USER, username='synthetic208', email='synthetic@example.invalid', name='Synthetic #208')
        if path == '/api/v1/auth/desktop/devices':
            if method == 'POST':
                require(json.loads(body)['device_id'] == DEVICE, 'device registration owner')
                s.counts['device_registrations'] += 1
            return 200, [device] if method == 'GET' else device
        if path == '/api/v1/auth/desktop/session' and method == 'POST':
            # Legacy self-hosted server: native code explicitly keeps the existing session on 404.
            require(json.loads(body)['device_id'] == DEVICE, 'device session owner')
            s.counts['legacy_session_probes'] += 1
            return 404, None
        if path.endswith('/sync-config/capabilities'):
            target = parse_qs(urlsplit(self.path).query)['source_account_id'][0]
            return 200, dict(protocol='desktop-sync-config/staged-v1', unlimited_usernames=True,
                             config_revision=s.config_revisions[target], inline_bytes=2097152, part_bytes=2097152)
        if path.endswith('/sync-config') and method == 'PUT':
            s.counts['config_writes'] += 1
            data = json.loads(body)
            target = data['target']['source_account_id']
            key = data['mutation_id']
            if key in s.config_receipts:
                return 200, s.config_receipts[key]
            require(data.get('base_revision', s.config_revisions[target]) == s.config_revisions[target], 'config revision')
            s.config_revisions[target] += 1
            receipt = {**{k: data[k] for k in ('mutation_id', 'local_revision', 'target')}, 'saved': True,
                       'config_revision': s.config_revisions[target]}
            s.config_receipts[key] = receipt
            return 200, receipt
        if path == space_path + '/desktop/message-keys':
            data = json.loads(body)
            kind = next(k for k, a in ACCOUNTS.items() if a == data['source_account_id'])
            seen = s.seen[kind]
            require(all(q['username'] in s.allowed[kind] for q in data['queries']), 'message-keys scope')
            return 200, dict(list=[dict(username=q['username'], keys=[dict(message_key=k, occurred_at=utc(seen[q['username'], k]))
                      for k in q['keys'] if (q['username'], k) in seen]) for q in data['queries']])
        if path == space_path + '/desktop/conversation-lookup':
            return 200, dict(conversation=None)
        if path == space_path + '/chat/uploads' and method == 'POST':
            s.counts['create_requests'] += 1
            data = json.loads(body)
            kind = data['source_type']
            require(kind in ACCOUNTS and data['source_account_id'] == ACCOUNTS[kind] and data['device_id'] == DEVICE
                    and data['idempotency_key'] and re.fullmatch('[a-f0-9]{64}', data['archive_sha256']), 'create owner/digest')
            existing = next((b for b in s.batches.values() if b['idempotency_key'] == data['idempotency_key']), None)
            if existing:
                require(all(existing[k] == data[k] for k in ('source_type', 'source_account_id', 'archive_sha256')), 'create replay')
                return 200, self.public_batch(existing)
            batch_id = len(s.batches) + 1
            batch = dict(data, id=batch_id, space_id=SPACE, uploaded_by_id=USER, status='created', message_count=0)
            s.batches[batch_id] = batch
            s.counts['batches'] += 1
            return 200, self.public_batch(batch)
        match = re.fullmatch(r'/api/v1/chat/uploads/(\d+)(?:/(archive|complete|cancel))?', path)
        if match:
            batch = s.batches[int(match[1])]
            kind = batch['source_type']
            if not match[2] and method == 'GET':
                s.counts['batch_status_gets'] += 1
                if batch['status'] == 'completed' and (not s.hold_completion or s.release.is_set()):
                    s.counts['completed_status_reads'] += 1
                return 200, self.public_batch(batch)
            if match[2] == 'archive' and method == 'PUT':
                s.counts['archive_attempts'] += 1
                data = BytesParser(policy=policy.default).parsebytes(
                    f'Content-Type: {self.headers["Content-Type"]}\r\n\r\n'.encode() + body)
                zipped = next(data.iter_parts()).get_payload(decode=True)
                require(hashlib.sha256(zipped).hexdigest() == batch['archive_sha256']
                        and len(zipped) == batch['archive_size'], 'archive digest/size')
                with zipfile.ZipFile(io.BytesIO(zipped)) as archive:
                    manifest = json.loads(archive.read('manifest.json'))
                    rows = [json.loads(line) for line in archive.read('messages.jsonl').splitlines()]
                    conversations = [json.loads(line)['conversation_id'] for line in archive.read('conversations.jsonl').splitlines()]
                    parts = [json.loads(line) for line in archive.read('message_parts.jsonl').splitlines()]
                refs = {(r['conversation_id'], int(r['source_message_id'])): (r['message_key'], int(timestamp(r['occurred_at']))) for r in rows}
                names = {name for name, _ in refs}
                expected = s.expected[kind] | s.prior[kind]
                require(manifest['platform'] == kind and manifest['source_namespace'] == ACCOUNTS[kind]
                        and len(refs) == len(rows) == manifest['counts']['messages'] > 0
                        and len(names) == len(conversations) == manifest['counts']['conversations']
                        and names == set(conversations) == set(manifest['scope']['conversation_ids'])
                        and names <= s.allowed[kind]
                        and all(expected.get(ref) == at for ref, (_, at) in refs.items()), 'archive owner/scope/selection')
                require(set(manifest['whitelist_snapshot']) == s.allowed[kind], 'archive allowlist')
                keys = {(name, key) for (name, _), (key, _) in refs.items()}
                require(len(keys) == len(refs) and all((part['conversation_id'], part['message_key']) in keys
                        for part in parts), 'archive parts and unique keys')
                batch['refs'] = refs
                batch['archive_received_at'] = utc()
                s.counts['archives'] += 1
                return 200, {}
            if match[2] == 'complete' and method == 'POST':
                s.counts['completion_requests'] += 1
                new = set(batch['refs']) - s.prior[kind].keys() - s.ingested[kind]
                s.ingested[kind].update(new)
                s.seen[kind].update({(name, key): at for (name, _), (key, at) in batch['refs'].items()})
                batch.update(status='completed', message_count=len(new))
                s.counts[f'{kind}_new_messages'] += len(new)
                if s.hold_completion and not s.withheld.is_set():
                    s.counts['lost_responses'] += 1
                    return 0, None
                return 200, {}
            if match[2] == 'cancel' and method == 'POST':
                s.counts['cancellations'] += 1
                batch['status'] = 'cancelled'
                return 200, {}
        if method == 'GET' and ('/me/entitlements' in path or 'summary-config' in path):
            return 404, None
        # Empty read-only surfaces used by the packaged front end; no browser or real service.
        require(method == 'GET', 'unexpected mock write')
        return 200, dict(list=[], pagination=dict(total=0, next=None))

    def public_batch(self, batch):
        result = {k: v for k, v in batch.items() if k != 'refs'}
        if (result['status'] == 'completed' and self.server.hold_completion
                and not self.server.release.is_set()):
            result.update(status='processing', message_count=0)
        return result

    do_GET = do_POST = do_PUT = handle_request


class Case:
    def __init__(self, root, size, server, restart=False, head=False, active_chats=1):
        self.root, self.size, self.server, self.restart = root, size, server, restart
        self.home = root / 'home'
        self.data = self.home / 'Library/Application Support' / DEV
        self.data.mkdir(parents=True)
        self.tmp = root / 'tmp'
        self.tmp.mkdir()
        self.now = int(time.time())
        self.control_at = self.now - 600
        self.stale_at = self.now - 8 * 86400
        self.probes = {'absent': size - 2, 'stale': size - 1, 'control': 1 if head else size, 'unselected': size + 1}
        self.active_roles = ['control']
        if active_chats > 1:
            reserved = set(self.probes.values())
            candidates = range(1, size + 1) if head else range(size, 0, -1)
            for index in (i for i in candidates if i not in reserved):
                role = f'active-{index}'
                self.probes[role] = index
                self.active_roles.append(role)
                if len(self.active_roles) == active_chats:
                    break
        self.wa = self.home / 'Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite'
        wx = self.home / 'Documents/xwechat_files' / ACCOUNTS['wechat'] / 'db_storage'
        self.wx_session, self.wx_message = wx / 'session/session.db', wx / 'message/message_0.db'
        self.task_db = self.data / 'client-tasks.sqlite'
        self.expected = {k: {} for k in ACCOUNTS}  # {role: (chat, local_id, timestamp)}
        self.inserted_at = None
        self.store_version = None
        self._revision, self._snapshot = -1, None
        self._seed()

    @staticmethod
    def name(kind, index):
        return f'session-{index:05d}@g.us' if kind == 'whatsapp' else f'wx_fixture_{index:05d}'

    def message_id(self, kind, index, new):
        return (self.size + 1) * int(new) + index if kind == 'whatsapp' else 1 + int(new)

    def _seed(self):
        s, n = self.server, self.size
        allowed = {kind: [self.name(kind, i) for i in range(1, n + 1)] for kind in ACCOUNTS}
        s.allowed = {kind: set(names) for kind, names in allowed.items()}
        cursors, sources = {}, {}
        owners = {a: request_owner(s.base, k) for k, a in ACCOUNTS.items()}
        backup = dict(mode='interval', times=['18:00'], window_enabled=True, window_mode='allow',
                      window_start='00:00', window_end='00:00', days=list(range(7)), wifi_only=False, attachments='text')
        for kind, account in ACCOUNTS.items():
            names = allowed[kind]
            cursors[account] = {name: dict(time=self.control_at, local_id=self.message_id(kind, i, False), boundary_count=1)
                                for i, name in enumerate(names, 1) if not self.restart or i not in (n - 2, n - 1)}
            payload = dict(setup_state='completed', enabled=True, usernames=names, initial_ranges={},
                           backup=backup, sync_interval_seconds=60)
            sources[account] = dict(owner=owners[account], completed=True, backup_enabled=True,
                                    active=payload, acknowledged=payload, last_full_scan_at=self.now, recovery_review=2)
        self.initial = dict(active_account_id=ACCOUNTS['whatsapp'], user_settings_revision=1,
                            devify=dict(base_url=s.base, active_space_id=SPACE, device_id=DEVICE,
                                        device_label='Synthetic fixture', platform='macos'),
                            chat=dict(allowed_usernames={a: allowed[k] for k, a in ACCOUNTS.items()}, sync_interval_seconds=60),
                            backup=backup, language=dict(ui='English'),
                            sync=dict(enabled=True, owners=owners, cursors=cursors), runtime=dict(sources=sources))
        report(self.data / 'app-settings.json', self.initial)
        credentials = self.data / 'devify-credentials.json'
        report(credentials, dict(base_url=s.base, access=s.token, refresh='synthetic-fixture-only'))
        credentials.chmod(0o600)
        prefs = self.wa.parent / 'Library/Preferences/group.net.whatsapp.WhatsApp.shared.plist'
        prefs.parent.mkdir(parents=True)
        prefs.write_bytes(plistlib.dumps(dict(LastOwnJabberID=ACCOUNTS['whatsapp'], FullUserName='Synthetic #208')))
        with contextlib.closing(sqlite3.connect(self.wa)) as db, db:
            db.executescript('''CREATE TABLE ZWACHATSESSION(Z_PK INTEGER PRIMARY KEY,ZCONTACTJID TEXT,
                ZPARTNERNAME TEXT,ZLASTMESSAGEDATE REAL,ZLASTMESSAGETEXT TEXT,ZUNREADCOUNT INTEGER,ZLASTMESSAGE INTEGER);
                CREATE TABLE ZWAMESSAGE(Z_PK INTEGER PRIMARY KEY,ZCHATSESSION INTEGER,ZISFROMME INTEGER,
                ZMESSAGETYPE INTEGER,ZMESSAGEDATE REAL,ZFROMJID TEXT,ZTEXT TEXT,ZMEDIAITEM INTEGER,ZSTANZAID TEXT);
                CREATE INDEX session_jid ON ZWACHATSESSION(ZCONTACTJID);
                CREATE INDEX message_session ON ZWAMESSAGE(ZCHATSESSION,ZMESSAGEDATE,Z_PK);''')
            db.executemany('INSERT INTO ZWACHATSESSION VALUES(?,?,?, ?,?,0,NULL)',
                           ((i, self.name('whatsapp', i), 'Synthetic', self.control_at - EPOCH - 1, 'Synthetic')
                            for i in range(1, n + 2) if not self.restart or i != n - 2))
        self.wx_session.parent.mkdir(parents=True)
        self.wx_message.parent.mkdir(parents=True)
        with contextlib.closing(sqlite3.connect(self.wx_session)) as db, db:
            db.execute('CREATE TABLE Session(username TEXT PRIMARY KEY,last_timestamp INTEGER,summary TEXT,display_name TEXT,last_msg_local_id INTEGER)')
            db.executemany('INSERT INTO Session VALUES(?,?,?,?,NULL)',
                           ((self.name('wechat', i), self.control_at - 1, 'Synthetic', 'Synthetic')
                            for i in range(1, n + 2) if not self.restart or i != n - 2))
        for kind in ACCOUNTS:
            for role in self.active_roles:
                i = self.probes[role]
                old = self._write(kind, i, self.control_at, False)
                s.prior[kind][(self.name(kind, i), old)] = self.control_at
                old_key = f'srv:fixture-{old}' if kind == 'whatsapp' else f'src:{old}'
                s.seen[kind][(self.name(kind, i), old_key)] = self.control_at
            self._write(kind, self.probes['unselected'], self.control_at, False)
            if self.restart:
                self._write(kind, self.probes['stale'], self.stale_at, False)

    @staticmethod
    def wx_table(name):
        return 'Msg_' + hashlib.md5(name.encode(), usedforsecurity=False).hexdigest()

    def _write(self, kind, index, at, new):
        name = self.name(kind, index)
        local_id = self.message_id(kind, index, new)
        if kind == 'whatsapp':
            with contextlib.closing(sqlite3.connect(self.wa)) as db, db:
                db.execute('INSERT INTO ZWAMESSAGE VALUES(?,?,0,0,?,\'fixture\',\'Synthetic only\',NULL,?)',
                           (local_id, index, at - EPOCH, f'fixture-{local_id}'))
                db.execute('INSERT OR REPLACE INTO ZWACHATSESSION VALUES(?,?,\'Synthetic\',?,\'Synthetic\',0,?)',
                           (index, name, at - EPOCH, local_id))
        else:
            with contextlib.closing(sqlite3.connect(self.wx_message)) as db, db:
                table = self.wx_table(name)
                db.execute(f'CREATE TABLE IF NOT EXISTS {table}(local_id INTEGER PRIMARY KEY,server_id INTEGER,create_time INTEGER,message_content TEXT,local_type INTEGER)')
                db.execute(f'INSERT INTO {table} VALUES(?,?,?,\'Synthetic only\',1)', (local_id, index * 10 + local_id, at))
            with contextlib.closing(sqlite3.connect(self.wx_session)) as db, db:
                db.execute('INSERT OR REPLACE INTO Session VALUES(?,?,\'Synthetic\',\'Synthetic\',?)', (name, at, local_id))
        return local_id

    def precheck(self, state):
        evidence = {}
        for kind, account in ACCOUNTS.items():
            absent, stale = (self.probes[r] for r in ('absent', 'stale'))
            names = [self.name(kind, i) for i in (absent, stale)]
            if kind == 'whatsapp':
                with contextlib.closing(sqlite3.connect(self.wa)) as db:
                    absent_rows = db.execute('SELECT count(*) FROM ZWAMESSAGE WHERE ZCHATSESSION=?', (absent,)).fetchone()[0]
                    absent_head = db.execute('SELECT count(*) FROM ZWACHATSESSION WHERE Z_PK=?', (absent,)).fetchone()[0]
                    latest = db.execute('SELECT max(ZMESSAGEDATE) FROM ZWAMESSAGE WHERE ZCHATSESSION=?', (stale,)).fetchone()[0] + EPOCH
            else:
                with contextlib.closing(sqlite3.connect(self.wx_session)) as db:
                    absent_head = db.execute('SELECT count(*) FROM Session WHERE username=?', (names[0],)).fetchone()[0]
                with contextlib.closing(sqlite3.connect(self.wx_message)) as db:
                    absent_rows = db.execute('SELECT count(*) FROM sqlite_master WHERE type=\'table\' AND name=?', (self.wx_table(names[0]),)).fetchone()[0]
                    latest = db.execute(f'SELECT max(create_time) FROM {self.wx_table(names[1])}').fetchone()[0]
            age = int(time.time() - latest)
            checks = dict(prechecked=all(x in state['chat']['allowed_usernames'][account] for x in names),
                          no_cursor=all(x not in state['sync']['cursors'][account] for x in names),
                          no_custom_range=all(x not in state['chat'].get('initial_ranges', {}).get(account, {}) for x in names),
                          absent_no_head_or_rows=absent_head == absent_rows == 0, outside_default_seven_days=WEEK < age,
                          stale_message_age_s=age, recent_full_scan=self.scan_unchanged(state, account))
            require(all(checks.values()), 'restart fixture preconditions were not met')
            evidence[kind] = checks
        return evidence

    def insert(self, roles, kinds=tuple(ACCOUNTS), same_second=False):
        with self.server.lock:
            # Source rows and session summaries are changed atomically per DB, with the app stopped.
            for kind in kinds:
                for role in (*roles, 'unselected'):
                    index = self.probes[role]
                    at = self.control_at if same_second and role == 'control' else int(time.time()) - 1
                    local_id = self._write(kind, index, at, True)
                    if role != 'unselected':
                        name = self.name(kind, index)
                        self.expected[kind][role] = (name, local_id, at)
                        self.server.expected[kind][name, local_id] = at
            self.inserted_at = time.time()

    def read(self):
        if not self.task_db.is_file():
            return self._snapshot
        try:
            with contextlib.closing(sqlite3.connect(self.task_db.as_uri() + '?mode=ro', uri=True, timeout=.2)) as db:
                db.execute('BEGIN')
                row = db.execute('SELECT revision FROM state WHERE id=1').fetchone()
                if row is None:
                    return self._snapshot
                rev = row[0]
                if rev != self._revision:
                    version = db.execute('PRAGMA user_version').fetchone()[0]
                    raw = json.loads(db.execute('SELECT body FROM state WHERE id=1').fetchone()[0])
                    require(version in (1, 2), f'unrecognized task-store schema version {version}')
                    state = raw if version == 1 else raw['settings']
                    if version == 2:
                        # Read only the fixture probes from row-backed progress;
                        # never load the full cursor matrix into the polling process.
                        cursors = state['sync']['cursors']
                        for kind, account in ACCOUNTS.items():
                            names = [self.name(kind, index) for index in self.probes.values()]
                            placeholders = ','.join('?' for _ in names)
                            cursors[account] = {name: json.loads(body) for name, body in db.execute(
                                f'SELECT username,body FROM sync_progress WHERE kind=0 AND account_id=? AND username IN ({placeholders})',
                                (account, *names))}
                    jobs = [json.loads(row[0]) for row in db.execute('SELECT body FROM uploads ORDER BY ordinal')]
                    self._snapshot, self._revision = (state, jobs), rev
                    self.store_version = version
        except sqlite3.OperationalError as exc:
            pending = {'database is locked', 'database table is locked'}
            if self._revision < 0:
                pending.add('no such table: state')
            if str(exc) not in pending:
                raise
        return self._snapshot

    def persisted_empty_checks(self):
        with contextlib.closing(sqlite3.connect(self.task_db.as_uri() + '?mode=ro', uri=True)) as db:
            if db.execute("SELECT 1 FROM sqlite_master WHERE name='backup_empty_checks' AND type='table'").fetchone() is None:
                return None
            probes = {}
            for kind in ACCOUNTS:
                probes[kind] = {role: bool(db.execute(
                    'SELECT 1 FROM backup_empty_checks WHERE username=? AND length(scope)=32 AND length(fingerprint)=16 AND checked_at>=?',
                    (self.name(kind, self.probes[role]), self.now)).fetchone())
                    for role in ('absent', 'stale')}
            return probes

    def scan_unchanged(self, state, account):
        source = state['runtime']['sources'][account]
        if 'last_full_scan_at' not in source:
            return None
        return (source['last_full_scan_at'] == self.now and source.get('scan_remaining', 0) == 0
                and 0 <= time.time() - self.now < 86400)

    def summary(self, snapshot, started=0):
        counters, accepted = self.server.snapshot()
        state, jobs = snapshot or (self.initial, [])
        sources = state['runtime']['sources']
        sources_ok = set(sources) == set(ACCOUNTS.values())
        result = dict(server=counters, app_data_isolated=(self.data / 'client-runtime.lock').is_file(),
                      durable_task_snapshot=snapshot is not None, task_store_version=self.store_version,
                      state_source='sqlite' if snapshot else 'seed_not_runtime_evidence',
                      sources_exact=sources_ok, platforms={})
        for kind, account in ACCOUNTS.items():
            owner = request_owner(self.server.base, kind)
            selected = state['chat']['allowed_usernames'].get(account, [])
            selected_set = set(selected)
            matched = self.server.allowed[kind] == selected_set and len(selected) == self.size
            source = sources.get(account, {})
            cursors = state['sync']['cursors'].get(account, {})
            own = [j for j in jobs if j.get('account_id') == account]
            verified = [j for j in own if j['status'] == 'completed' and j.get('verified_completion_digest')]
            expected = self.server.expected[kind] | self.server.prior[kind]

            def valid_job(job):
                scope = job.get('scope') or {}
                refs = scope.get('message_selection', {})
                names = set(scope.get('usernames', []))
                return (job.get('owner') == owner and job['space_id'] == SPACE
                        and scope.get('base_url') == self.server.base and names == set(refs) and bool(names)
                        and names <= selected_set and all(values for values in refs.values())
                        and all(expected.get((name, ref['local_id'])) == ref['time']
                                for name, values in refs.items() for ref in values))

            probes = {}
            for role, (name, local_id, at) in self.expected[kind].items():
                cursor = cursors.get(name, {})
                detected = [j for j in own if any(r['local_id'] == local_id and r['time'] == at
                            for r in ((j.get('scope') or {}).get('message_selection') or {}).get(name, []))]
                confirmations = [j for j in detected if j in verified]
                first = min((timestamp(j['created_at']) for j in detected), default=None)
                confirmed = min((timestamp(j['updated_at']) for j in confirmations), default=None)
                probes[role] = dict(selected_in_durable_job=bool(detected), accepted_by_mock=(name, local_id) in accepted[kind],
                                    durable_completion=bool(confirmations), cursor_matches=(cursor.get('time'), cursor.get('local_id')) == (at, local_id),
                                    detected_s=round(first - started, 3) if first and started else None,
                                    confirmed_s=round(confirmed - started, 3) if confirmed and started else None,
                                    detect_to_confirm_s=round(confirmed - first, 3) if first and confirmed else None)
            result['platforms'][kind] = dict(selected=len(selected), selection_matches=matched,
                owner_matches=source.get('owner') == owner and state['sync']['owners'].get(account) == owner,
                full_scan_unchanged=self.scan_unchanged(state, account) if sources_ok else False,
                last_run_at=source.get('last_run_at'), scan_index=source.get('scan_index', 0),
                scan_remaining=source.get('scan_remaining', 0), durable_jobs=len(own), verified_jobs=len(verified),
                job_statuses=dict(Counter(j['status'] for j in own)), durable_owner_and_refs_match=all(map(valid_job, own)),
                jobs=[dict(batch_id=j.get('batch_id'), status=j['status'], owner_and_refs_match=valid_job(j),
                           selected_messages=sum(map(len, ((j.get('scope') or {}).get('message_selection') or {}).values())),
                           completion_verified=j in verified) for j in own],
                source_failures=source.get('failures', 0), source_has_error=bool(source.get('last_error') or source.get('wechat_key_failure')),
                accepted_new=len(accepted[kind]), expected_new=len(self.expected[kind]), probes=probes)
        result['unowned_jobs'] = len(jobs) - sum(p['durable_jobs'] for p in result['platforms'].values())
        return result


# Use an exact-port sandbox, not localhost:*; the app cannot even reach the other installed local API.
class Guard:
    def __init__(self, case):
        self.case = case
        with socket.socket() as reserved:
            reserved.bind(('127.0.0.1', 0))
            port = reserved.getsockname()[1]
        require(port not in (18765, 18766, 47832) and port != case.server.server_port, 'unsafe fixture port')
        self.env = dict(PATH='/usr/bin:/bin:/usr/sbin:/sbin', HOME=str(case.home), CFFIXED_USER_HOME=str(case.home),
                        TMPDIR=str(case.tmp), WECHAT_AGENT_BIND=f'127.0.0.1:{port}', NO_PROXY='127.0.0.1,localhost')
        roots = {str(Path.home().resolve()), '/Users/apple', '/Users/ray', '/Applications'}
        require(not any(case.root.is_relative_to(Path(root)) for root in roots), 'fixture under protected home/application directory')
        denied = ' '.join(f'(subpath {json.dumps(root, ensure_ascii=False)})' for root in sorted(roots))
        conf = case.root / 'loopback.sb'
        conf.write_text(f'''(version 1)
(allow default)
(deny network*)
(allow network-outbound (remote tcp "localhost:{case.server.server_port}"))
(allow network-bind (local tcp "localhost:{port}"))
(allow network-inbound (local tcp "localhost:{port}"))
(deny file-write*)
(allow file-write* (subpath {json.dumps(str(case.root), ensure_ascii=False)}))
(deny file-read* {denied})
(deny appleevent-send)
''')
        self.command = ['/usr/bin/sandbox-exec', '-f', str(conf)]
        self.ports = dict(mock=case.server.server_port, dev_api_bind=port)
        with socket.socket() as forbidden:
            forbidden.bind(('127.0.0.1', 0))
            forbidden.listen()
            self._check(forbidden.getsockname()[1])

    def _check(self, forbidden):
        # Exercise the kernel guard without attempting non-loopback traffic or reading real contents.
        probe = '''import ctypes, os, socket, sys

def denied(call):
    try: call()
    except PermissionError: return
    raise SystemExit(5)

with socket.create_connection(('127.0.0.1', int(sys.argv[1])), timeout=2): pass
denied(lambda: socket.create_connection(('127.0.0.1', int(sys.argv[2])), timeout=2))
if sys.argv[3] != '/':
    denied(lambda: os.open(sys.argv[3], os.O_RDONLY | os.O_DIRECTORY))
# Foundation home, not just getenv: NSHomeDirectory returns an NSString (CFString toll-free).
foundation = ctypes.CDLL('/System/Library/Frameworks/Foundation.framework/Foundation')
core = ctypes.CDLL('/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation')
foundation.NSHomeDirectory.restype = ctypes.c_void_p
core.CFStringGetCString.argtypes = (ctypes.c_void_p, ctypes.c_void_p, ctypes.c_long, ctypes.c_uint32)
core.CFStringGetCString.restype = ctypes.c_bool
out = ctypes.create_string_buffer(4096)
if not core.CFStringGetCString(foundation.NSHomeDirectory(), out, len(out), 0x08000100):
    raise SystemExit(6)
if os.path.realpath(os.fsdecode(out.value)) != os.path.realpath(os.environ['HOME']):
    raise SystemExit(7)
'''
        check = subprocess.run(self.command + [sys.executable, '-I', '-c', probe,
                                               str(self.ports['mock']), str(forbidden), str(Path.home().resolve())],
                               env=self.env, cwd=self.case.root, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=12)
        require(check.returncode == 0, f'sandbox/Foundation preflight failed (exit {check.returncode})')


class Native:
    def __init__(self, exe, guard, log, label, interval):
        self.args, self.guard, self.log, self.label, self.interval = guard.command + [str(exe)], guard, log, label, interval
        self.samples = []
        self.proc = None

    def __enter__(self):
        self.wall, self.start = time.time(), time.monotonic()
        self.proc = subprocess.Popen(self.args, env=self.guard.env, cwd=self.guard.case.root,
                                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                     start_new_session=True)
        self.stream = (self.log / f'{self.label}.samples.tsv').open('w', buffering=1)
        self.stream.write('elapsed_s\tcpu_s\trss_kib\n')
        return self

    def __exit__(self, *_):
        self.stop()
        self.stream.close()

    def stop(self, abrupt=False):
        if self.proc.poll() is None:
            if abrupt:
                self.proc.kill()
            else:
                self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)

    @property
    def elapsed(self):
        return time.monotonic() - self.start

    def sample(self):
        if self.proc.poll() is not None:
            raise NativeExit(f'owned app exited during {self.label} (exit {self.proc.returncode})')
        stats = subprocess.run(['/bin/ps', '-p', str(self.proc.pid), '-o', 'rss=', '-o', 'time='],
                               capture_output=True, text=True, check=False, timeout=3).stdout.split()
        if len(stats) == 2:
            cpu = 0.0
            for field in stats[1].split(':'):
                cpu = cpu * 60 + float(field)
            point = self.elapsed, cpu, int(stats[0])
            self.samples.append(point)
            self.stream.write(f'{point[0]:.3f}\t{point[1]:.3f}\t{point[2]}\n')

    def measure(self, begin=0):
        rows = self.samples[begin:]
        if not rows:
            return dict(samples=0)
        elapsed, cpu, _ = rows[-1]
        delta = elapsed - rows[0][0] if begin else elapsed
        cpu -= rows[0][1] if begin else 0
        rates = [100 * (b[1] - a[1]) / (b[0] - a[0]) for a, b in zip(rows, rows[1:])]
        return dict(samples=len(rows), wall_s=round(delta, 3), cpu_s=round(cpu, 3),
                    cpu_mean_pct_one_core=round(100 * cpu / delta, 2) if delta else None,
                    cpu_peak_sample_pct_one_core=round(max(rates), 2) if rates else None,
                    peak_rss_mib=round(max(r[2] for r in rows) / 1024, 2))

    def observe(self, case, timeout, until):
        end = self.elapsed + timeout
        value = None
        while self.elapsed < end:
            self.sample()
            value = case.read()
            if value and until(value):
                break
            time.sleep(self.interval)
        return value


def integrity(summary, strict_scan=False):
    counts = summary['server']
    return (summary['app_data_isolated'] and summary['durable_task_snapshot']
            and summary['sources_exact'] and summary['unowned_jobs'] == 0
            and not any(counts.get(k, 0) for k in ('rejected_contract', 'handler_error', 'config_writes', 'cancellations'))
            and all(x['selection_matches'] and x['owner_matches']
                    and (x['full_scan_unchanged'] is True or (not strict_scan and x['full_scan_unchanged'] is None))
                    and x['durable_owner_and_refs_match'] and not x['source_has_error']
                    for x in summary['platforms'].values()))


def complete(summary):
    return all(p['accepted_new'] == p['expected_new'] and all(
        all(v[k] for k in ('selected_in_durable_job', 'accepted_by_mock', 'durable_completion', 'cursor_matches'))
        for v in p['probes'].values()) for p in summary['platforms'].values())


def ran_in(summary, started):
    return all(timestamp(p['last_run_at']) >= int(started) for p in summary['platforms'].values())


def observed_idle_checks(summary, started):
    return ran_in(summary, started) or all(p['full_scan_unchanged'] is None and p['scan_remaining'] > 0
                                          for p in summary['platforms'].values())


def idle(exe, guard, out, args, first):
    case = guard.case
    with Native(exe, guard, out, 'idle', args.sample_seconds) as app:
        unexpected = None
        begin = 0
        try:
            app.observe(case, args.timeout, lambda v: observed_idle_checks(case.summary(v), app.wall))
            begin = len(app.samples)
            app.observe(case, args.idle_seconds, lambda _: False)
        except NativeExit as exc:
            unexpected = str(exc)
        app.stop()
        state = case.read()
        result = case.summary(state)
        result.update(ports=guard.ports, foundation_home_check=True, measured=app.measure(), idle_after_first_check=app.measure(begin),
                      status='pass' if (observed_idle_checks(result, app.wall) and integrity(result) and not result['server'].get('batches')
                                        and all(not p['durable_jobs'] for p in result['platforms'].values())) else 'fail')
        if unexpected:
            result.update(status='blocked', error=unexpected)
        elif state is None:
            result.update(status='no_durable_state_within_window')
        if first and result['status'] == 'pass':
            if any(p['full_scan_unchanged'] is None for p in result['platforms'].values()):
                result.update(status='unsupported_no_full_scan_marker', error='this build lacks durable full-scan gating metadata')
            else:
                result['precheck_after_initial_phase'] = case.precheck(state[0])
                result['persisted_empty_checks'] = case.persisted_empty_checks()
        report(out / 'idle.json', result)
        return result


def active(exe, guard, out, args, restart=False):
    case = guard.case
    with Native(exe, guard, out, 'relaunch' if restart else 'active', args.sample_seconds) as app:
        def finished(snapshot):
            summary = case.summary(snapshot)
            if complete(summary):
                return True
            # Observe an entire activity-probe interval with the same-second
            # positive controls confirmed before classifying the no-cursor miss.
            return (restart and app.elapsed >= 32 and controls_confirmed(summary)
                    and not any(p['probes'][role]['selected_in_durable_job'] for p in summary['platforms'].values()
                                for role in ('absent', 'stale')))

        unexpected = None
        try:
            app.observe(case, args.timeout, finished)
        except NativeExit as exc:
            unexpected = str(exc)
        app.stop()
        state = case.read()
        result = case.summary(state, app.wall)
        result.update(ports=guard.ports, foundation_home_check=True, measured=app.measure(),
                      insert_to_launch_s=round(app.wall - case.inserted_at, 3))
        if restart:
            result['eligible_turn_after_launch'] = ran_in(result, app.wall) or controls_confirmed(result)
        valid = integrity(result, strict_scan=restart)
        result['status'] = ('pass' if valid and complete(result) else
                            'missing_after_eligible_restart' if restart and valid and controls_confirmed(result)
                            and result['measured'].get('wall_s', 0) >= 32 else 'fail')
        if unexpected:
            result.update(status='blocked', error=unexpected)
        elif state is None:
            result.update(status='no_durable_state_within_window')
        if args.deadline_seconds is not None:
            confirmations = [
                probe['confirmed_s']
                for platform in result['platforms'].values()
                for probe in platform['probes'].values()
            ]
            elapsed = (round(max(confirmations) + result['insert_to_launch_s'], 3)
                       if confirmations and all(t is not None for t in confirmations) else None)
            met = elapsed is not None and elapsed <= args.deadline_seconds
            result.update(confirmation_deadline_s=args.deadline_seconds,
                          insert_to_last_confirm_s=elapsed, confirmation_deadline_met=met)
            if result['status'] == 'pass' and not met:
                result['status'] = 'confirmation_deadline_missed'
        report(out / ('relaunch.json' if restart else 'active.json'), result)
        return result


def controls_confirmed(summary):
    return all(p['probes']['control']['durable_completion'] and p['probes']['control']['cursor_matches']
               for p in summary['platforms'].values())


def retry(exe, guard, out, args):
    case = guard.case
    s = case.server
    case.insert(('control',), ('whatsapp',))
    s.hold_completion = True
    with Native(exe, guard, out, 'before-stop', args.sample_seconds) as app:
        app.observe(case, args.timeout, lambda _: s.withheld.is_set())
        require(s.withheld.is_set(), 'mock did not withhold a completion response')
        app.stop(abrupt=True)
        snapshot = case.read()
        before = case.summary(snapshot, app.wall)
        matches = [j for j in snapshot[1] if j['account_id'] == ACCOUNTS['whatsapp']]
        require(len(matches) == 1 and matches[0].get('batch_id') and matches[0].get('create_started')
                and matches[0]['status'] != 'completed', 'no durable unconfirmed original batch at interruption')
        original = matches[0]
        before.update(measured=app.measure(), owned_process_sigkill=(app.proc.returncode == -signal.SIGKILL))
        report(out / 'before-stop.json', before)
    s.release.set()
    with Native(exe, guard, out, 'after-stop', args.sample_seconds) as app:
        app.observe(case, args.timeout, lambda v: complete(case.summary(v)))
        app.stop()
        snapshot = case.read()
        result = case.summary(snapshot)
        matches = [j for j in snapshot[1] if j['id'] == original['id']]
        same_job = len(matches) == 1 and all(matches[0][k] == original[k]
            for k in ('owner', 'scope', 'batch_id', 'create_key', 'package_digest'))
        counters = result['server']
        exact_once = (all(counters.get(k) == 1 for k in ('create_requests', 'archives', 'completion_requests', 'lost_responses'))
                      and counters.get('completed_status_reads', 0) >= 1)
        cursor_before = before['platforms']['whatsapp']['probes']['control']['cursor_matches']
        receipt = matches[0].get('updated_at') if same_job and matches[0]['status'] == 'completed' else None
        result.update(ports=guard.ports, foundation_home_check=True, measured=app.measure(),
                      relaunch_to_confirm_s=round(timestamp(receipt) - app.wall, 3) if receipt else None,
                      same_original_job=same_job, no_resubmit=exact_once,
                      status='pass' if before['owned_process_sigkill'] and not cursor_before and same_job and exact_once
                      and integrity(result) and complete(result) else 'fail')
        report(out / 'after-stop.json', result)
        return result


def with_case(args, out, exe, size, purpose, restart=False):
    out.mkdir()
    with tempfile.TemporaryDirectory(prefix='isolated-', dir=out) as tmp, LocalServer() as server:
        case = Case(Path(tmp), size, server, restart, head=not restart and args.active_position == 'head',
                    active_chats=args.active_chats if purpose == 'active' and not restart else 1)
        guard = Guard(case)
        if purpose == 'retry':
            return retry(exe, guard, out, args)
        if restart:
            report(out / 'seed-precheck.json', case.precheck(case.initial))
        if purpose == 'idle' or restart:
            first = idle(exe, guard, out, args, restart)
            if first['status'] != 'pass' or not restart:
                return first
            # Wait out the normal minute interval with the signed app stopped.
            # No settings/clock rewrites and no manual sync or full-scan trigger.
            next_due = max(timestamp(p['last_run_at']) for p in first['platforms'].values()) + 61
            remaining = max(0, next_due - time.time())
            require(remaining <= 61, 'clock moved back after the initial phase')
            report(out / 'relaunch-plan.json', dict(wait_stopped_s=round(remaining, 3),
                   next_normal_check_utc=utc(next_due), full_scan_requested=False))
            print(f'{utc()} restart: initial check recorded; waiting {remaining:.0f}s with app stopped', flush=True)
            time.sleep(remaining)
        case.insert(('absent', 'stale', 'control') if restart else case.active_roles, same_second=restart)
        return active(exe, guard, out, args, restart)


def provenance(bundle, qa):
    require(bundle.name == 'AIMyChats Dev.app', 'expected an AIMyChats Dev bundle')
    require(not bundle.is_relative_to(Path('/Applications')), 'use a QA copy, not the installed app')
    info = plistlib.loads((bundle / 'Contents/Info.plist').read_bytes())
    require(info['CFBundleIdentifier'] == DEV and info['CFBundleExecutable'] == 'wechat-devify-bridge', 'not the Dev executable')
    executable = bundle / 'Contents/MacOS' / info['CFBundleExecutable']
    verified = subprocess.run(['/usr/bin/codesign', '--verify', '--deep', '--strict', str(bundle)], capture_output=True, timeout=60)
    require(verified.returncode == 0, 'bundle code signature failed deep/strict verification')
    details = subprocess.run(['/usr/bin/codesign', '-d', '--verbose=4', str(bundle)], capture_output=True, text=True, check=True, timeout=15)
    signature = dict(line.split('=', 1) for line in details.stderr.splitlines()
                     if line.startswith(('Authority=', 'CDHash=', 'Identifier=', 'TeamIdentifier=', 'Signature=')))
    require(signature.get('Identifier') == DEV and signature.get('CDHash'), 'unconfirmed signature identity')
    seal = bundle / 'Contents/_CodeSignature/CodeResources'
    marker = qa / 'baseline-commit'
    commit = marker.read_text().strip() if bundle == qa / 'baseline/AIMyChats Dev.app' and marker.is_file() else None
    require(commit is None or re.fullmatch('[a-f0-9]{40}', commit), 'invalid baseline commit marker')
    prior = Path('/tmp/aimychats-208-native-final.path')
    old = Path(prior.read_text().strip()) / 'fixture.py' if prior.is_file() else None
    return executable, dict(bundle=str(bundle), executable_sha256=digest(executable), code_resources_sha256=digest(seal),
                            info_plist_sha256=digest(bundle / 'Contents/Info.plist'), bundle_version=info.get('CFBundleShortVersionString'),
                            signature=signature, deep_strict_signature_verified=True, recorded_commit=commit,
                            commit_authority=('existing QA baseline marker; not independently bound to source'
                                              if commit else 'unknown unless separately identified by a build receipt'),
                            harness_sha256=digest(Path(__file__)), darwin_release=os.uname().release,
                            prior_fixture_sha256=digest(old) if old and old.is_file() else None,
                            prior_fixture_reuse='adapted schema and loopback routes, not imported/executed')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--qa-dir', type=Path, help='QA output parent (defaults to /tmp/aimychats-208-followup.path)')
    parser.add_argument('--bundle', type=Path, required=True, help='explicit path to a QA copy of signed AIMyChats Dev.app')
    parser.add_argument('--only', choices=('all', 'restart', 'perf', 'idle', 'active', 'retry'), default='all',
                        help='idle runs only the no-change half of the resource fixture (also for soaks)')
    parser.add_argument('--sizes', type=int, nargs='+', default=SIZES)
    parser.add_argument('--active-chats', type=int, default=1, help='selected conversations with one new message per platform in each active performance case')
    parser.add_argument('--active-position', choices=('head', 'tail'), default='tail',
                        help='perf/retry control position in the sorted scope; restart always uses the tail')
    parser.add_argument('--timeout', type=float, default=125, help='seconds per observed app phase')
    parser.add_argument('--deadline-seconds', type=float,
                        help='fail active cases if the last simulated confirmation is later than this many seconds after insertion')
    parser.add_argument('--idle-seconds', type=float, default=8, help='idle sampling after first durable due check')
    parser.add_argument('--sample-seconds', type=float, default=.4)
    args = parser.parse_args()
    if sys.platform != 'darwin' or min(args.sizes) < 4 or max(args.sizes) > 30000 or len(set(args.sizes)) != len(args.sizes) or not (args.timeout > 0 and args.idle_seconds > 0 and args.sample_seconds >= .2):
        parser.error('requires macOS, unique scope sizes 4..30000, positive durations and sampling >= .2 seconds')
    if not 1 <= args.active_chats <= min(300, min(args.sizes) - 2):
        parser.error('active chats must fit the requested roster and the fixture limit of 300')
    if args.deadline_seconds is not None and not 0 < args.deadline_seconds <= args.timeout:
        parser.error('confirmation deadline must be positive and within the observation timeout')
    os.umask(0o077)
    qa = (args.qa_dir or Path(Path('/tmp/aimychats-208-followup.path').read_text().strip())).resolve(strict=True)
    bundle = args.bundle.resolve(strict=True)
    out = Path(tempfile.mkdtemp(prefix='native-sidecar-', dir=qa))
    print(f'QA: {out}', flush=True)
    exe, info = provenance(bundle, qa)
    source = Path(__file__).read_bytes()
    require(hashlib.sha256(source).hexdigest() == info['harness_sha256'], 'harness source changed during startup')
    (out / 'harness-source.py').write_bytes(source)
    report(out / 'provenance.json', info)
    results = dict(provenance=info, started_at=utc(), host_load_at_start=os.getloadavg(), mode=args.only, sample_seconds=args.sample_seconds,
                   idle_seconds=args.idle_seconds, timeout_seconds=args.timeout, active_position=args.active_position, active_chats_per_source=args.active_chats,
                   measurement='ps main Dev PID only; sampled current RSS; CPU percentage of one core; excludes WebKit helpers, Python/mock and real services',
                   timing='persisted job created_at/updated_at minus app launch; cold startup included; loopback simulated confirmation',
                   scope='N configured session heads per source, sparse synthetic transcripts. Restart requires a recent '
                         'full-scan marker; perf preserves the packaged scheduler, including legacy scans. No real service.',
                   cases={})
    cases = []
    if args.only in ('all', 'restart'):
        cases.append(('restart-1001', 1001, 'active', True))
    if args.only in ('all', 'retry'):
        cases.append(('retry-1001', 1001, 'retry', False))
    if args.only in ('all', 'perf', 'idle', 'active'):
        for n in args.sizes:
            if args.only != 'active':
                cases.append((f'perf-{n}-0', n, 'idle', False))
            if args.only != 'idle':
                cases.append((f'perf-{n}-1', n, 'active', False))
    for key, n, purpose, restart in cases:
        print(f'{utc()} start {key}', flush=True)
        try:
            result = with_case(args, out / key, exe, n, purpose, restart)
        except (FixtureError, OSError, sqlite3.Error, subprocess.SubprocessError) as exc:
            result = dict(status='blocked', error=str(exc) if isinstance(exc, FixtureError) else type(exc).__name__)
        results['cases'][key] = result
        report(out / 'report.json', results)
        print(f'{utc()} {key}: {result["status"]}', flush=True)
    results.update(finished_at=utc(), host_load_at_end=os.getloadavg())
    _, after = provenance(bundle, qa)
    results['artifact_unchanged'] = all(after[k] == info[k] for k in (
        'executable_sha256', 'info_plist_sha256', 'code_resources_sha256', 'signature', 'recorded_commit'))
    report(out / 'report.json', results)
    return 0 if results['artifact_unchanged'] and all(r['status'] == 'pass' for r in results['cases'].values()) else 1


def interrupted(*_):
    raise KeyboardInterrupt


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, interrupted)
    try:
        raise SystemExit(main())
    except (FixtureError, OSError, subprocess.SubprocessError) as exc:
        sys.exit(str(exc) if isinstance(exc, FixtureError) else type(exc).__name__)
    except KeyboardInterrupt:
        sys.exit('interrupted; owned app stopped')
