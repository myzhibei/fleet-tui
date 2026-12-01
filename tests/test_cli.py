"""Offline tmux integration tests: python3 -m unittest discover -s tests -v.

Uses fake agents and a private tmux server; never invokes a model or touches
existing tmux sessions. Build the release binary first.
"""
import json
import fcntl
import struct
import sqlite3
import termios
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import tempfile
import time
import unittest

BINARY = Path(__file__).resolve().parents[1] / 'target/release/fleet'


@unittest.skipUnless(BINARY.exists(), 'build fleet --release first')
class LauncherTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='fleet-cli-test-')
        self.root = Path(self.temp.name)
        self.project = self.root / 'project with spaces'
        self.project.mkdir()
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        self.socket = 'fleet-test-' + str(os.getpid()) + '-' + str(time.time_ns())
        self.env = os.environ.copy()
        self.env.update(PATH=str(self.bin) + ':' + self.env['PATH'], TERM='xterm-256color')
        self.env.pop('TMUX', None)
        self.home = self.root / 'home'
        self.home.mkdir()
        self.env.update(HOME=str(self.home), CODEX_HOME=str(self.home / '.codex'), SHELL='/bin/bash')
        self.script('tmux', '#!/bin/sh\nexec /usr/bin/tmux -L ' + self.socket + ' "$@"\n')
        self.script('fleet', '#!/bin/sh\nexec "' + str(BINARY) + '" "$@"\n')

    def script(self, name, text):
        p = self.bin / name
        p.write_text(text)
        p.chmod(0o755)

    def tearDown(self):
        subprocess.run(['/usr/bin/tmux', '-L', self.socket, 'kill-server'],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.temp.cleanup()

    def fake_agent(self, name):
        rollout = self.root / 'rollout-fixture.jsonl'
        records = [
            {'type': 'session_meta', 'payload': {'cwd': str(self.project)}},
            {'type': 'turn_context', 'payload': {'model': 'fixture-model'}},
            {'type': 'event_msg', 'payload': {'type': 'task_started'}},
            {'type': 'event_msg', 'timestamp': '2026-11-28T00:00:00Z',
             'payload': {'type': 'token_count', 'info': {
                 'last_token_usage': {'total_tokens': 25000}, 'model_context_window': 100000},
                 'rate_limits': {'primary': {'used_percent': 42, 'window_minutes': 10080}, 'secondary': {'used_percent': 20, 'window_minutes': 300}}}},
            {'type': 'response_item', 'payload': {'type': 'function_call', 'name': 'update_plan',
             'arguments': json.dumps({'plan': [{'step': 'Build feature', 'status': 'in_progress'}]})}},
        ]
        rollout.write_text(''.join(json.dumps(r) + '\n' for r in records))
        marker = self.root / 'args.json'
        body = self.root / 'agent-body.sh'
        body.write_text('''#!/bin/bash
python3 - "$@" <<'RECORD'
import os,sys,json
with open(%r,'w') as f: json.dump([os.getcwd(),sys.argv[1:]],f)
RECORD
exec 3< %s
printf '\\n80%%%% context left\\n'
sleep 60
''' % (str(marker), str(rollout)))
        self.script(name, '#!/bin/bash\nexec -a ' + name + ' /bin/bash "' + str(body) + '" "$@"\n')
        return marker

    def start(self, name=None, args=(), executable=BINARY):
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 80, 0, 0))
        def terminal_session():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)
        proc = subprocess.Popen([str(executable), *([] if name is None else [name]), *args], cwd=self.project, env=self.env,
                                stdin=slave, stdout=slave, stderr=slave, preexec_fn=terminal_session)
        os.close(slave)
        self.addCleanup(os.close, master)
        self.addCleanup(lambda: proc.poll() is None and (proc.kill(), proc.wait()))
        return proc, master

    def detach(self, proc, master):
        # An attached client proves the launcher entered the agent, rather than
        # opening Fleet's dashboard. Detaching must then show that dashboard.
        for _ in range(100):
            clients = subprocess.run(['/usr/bin/tmux', '-L', self.socket, 'list-clients',
                                      '-F', '#{client_session}'], capture_output=True, text=True).stdout.splitlines()
            if clients:
                break
            time.sleep(.05)
        self.assertTrue(clients, 'launcher did not attach a tmux client')
        self.assertTrue(clients[0].startswith(('codex', 'claude')))
        subprocess.run(['/usr/bin/tmux','-L',self.socket,'detach-client','-s','='+clients[0]],check=True)
        self.wait_dashboard(proc, master)
        os.write(master, b'q')
        self.assertEqual(proc.wait(timeout=10),0)

    def wait_dashboard(self, proc, master):
        output = b''
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if select.select([master], [], [], .1)[0]:
                output += os.read(master, 65536)
                if b'waiting' in output and b'fleet' in output:
                    break
        self.assertIsNone(proc.poll(), 'Fleet exited instead of showing its dashboard')
        self.assertIn(b'waiting', output, 'detach did not return to the dashboard')
        self.assertIn(b'fleet', output)

    def snapshot(self):
        result = subprocess.run([str(BINARY), '--json'], env=self.env, text=True,
                                capture_output=True, timeout=10, check=True)
        return json.loads(result.stdout)

    def test_codex_launch_telemetry_literal_arguments_and_persistence(self):
        marker = self.fake_agent('codex')
        args = ['--model', 'value with spaces', "literal'quote;$(echo nope)"]
        proc, master = self.start('codex', args)
        for _ in range(100):
            if marker.exists():
                rows = self.snapshot()
                if rows and rows[0]['model'] == 'fixture-model' and rows[0]['context_used_percent'] == 25:
                    break
            time.sleep(.05)
        else:
            self.fail('agent telemetry did not appear')
        self.assertEqual(json.loads(marker.read_text()), [str(self.project), ["--no-daemon", *args]])
        row = rows[0]
        self.assertEqual(row['agent'], 'codex')
        self.assertEqual(row['state'], 'WORK')
        self.assertEqual(row['context_used_percent'], 25)  # file usage wins over the screen's 80% left
        self.assertEqual(row['plan'][0]['step'], 'Build feature')
        self.assertEqual(row['quota']['label'], 'Codex 7d quota')
        self.assertEqual(row['quota']['remaining_percent'], 58)
        self.assertEqual(len(row['quota_windows']), 2)
        self.assertEqual(row['quota_windows'][1]['remaining_percent'], 80)
        self.assertEqual(row['task'], 'Build feature')
        plain = subprocess.run(['bash', str(BINARY.parents[2] / 'fleet.sh'), '-a'],
                               env=self.env, text=True, capture_output=True, timeout=15, check=True)
        self.assertIn('25%', plain.stdout)
        self.assertIn('Codex 7d quota', plain.stdout)
        self.assertIn('58%', plain.stdout)
        self.assertIn('80%', plain.stdout)
        self.detach(proc, master)
        self.assertEqual(self.snapshot()[0]['session'], row['session'])

    def test_claude_launcher(self):
        marker = self.fake_agent('claude')
        proc, master = self.start('claude', ['--continue'])
        for _ in range(100):
            if marker.exists():
                break
            time.sleep(.05)
        self.assertEqual(json.loads(marker.read_text()), [str(self.project), ['--continue']])
        time.sleep(.2)
        self.detach(proc, master)
        self.assertTrue(self.snapshot()[0]['session'].startswith('claude-'))

    def test_plain_text_fallback_without_compiled_fleet(self):
        marker = self.fake_agent('codex')
        proc, master = self.start('codex')
        for _ in range(100):
            if marker.exists():
                rows = self.snapshot()
                if rows and rows[0]['context_used_percent'] == 25:
                    break
            time.sleep(.05)
        (self.bin / 'fleet').unlink()
        (self.bin / 'python3').symlink_to(sys.executable)
        env = dict(self.env, PATH=str(self.bin))
        result = subprocess.run(['/bin/bash', str(BINARY.parents[2] / 'fleet.sh'), '-a'],
                                env=env, capture_output=True, text=True, check=True, timeout=15)
        self.assertNotIn('20%',result.stdout)
        self.assertIn('IDLE',result.stdout)
        self.detach(proc, master)

    def test_executable_path_with_spaces(self):
        marker = self.fake_agent('codex')
        executable = self.root / 'agent executable with spaces'
        (self.bin / 'codex').rename(executable)
        (self.bin / 'codex').symlink_to(executable)
        proc, master = self.start('codex')
        for _ in range(100):
            if marker.exists():
                break
            time.sleep(.05)
        self.assertTrue(marker.exists())
        time.sleep(.1)
        self.detach(proc, master)

    def test_launch_inside_tmux_returns_from_popup_to_dashboard(self):
        marker = self.fake_agent('codex')
        ready = self.root / 'client-ready'
        subprocess.run([str(self.bin / 'tmux'), 'new-session', '-d', '-s', 'parent',
                        '-c', str(self.project), '/bin/sh', '-c',
                        'while [ ! -f "$1" ]; do sleep 0.02; done; "$2" codex; sleep 60',
                        'fleet-test-parent', str(ready), str(BINARY)], env=self.env, check=True)
        proc, master = self.start('attach-session', ['-t', '=parent'], executable=self.bin / 'tmux')
        for _ in range(100):
            clients = subprocess.run([str(self.bin / 'tmux'), 'list-clients', '-F', '#{client_session}'],
                                     capture_output=True, text=True, env=self.env).stdout.splitlines()
            if clients == ['parent']:
                break
            time.sleep(.05)
        else:
            self.fail('parent tmux client did not attach')
        ready.touch()
        for _ in range(100):
            clients = subprocess.run([str(self.bin / 'tmux'), 'list-clients', '-F', '#{client_session}'],
                                     capture_output=True, text=True, env=self.env).stdout.splitlines()
            if any(c.startswith('codex-') for c in clients) and marker.exists():
                break
            time.sleep(.05)
        else:
            self.fail('nested launcher did not attach Codex in a popup')
        self.assertEqual(json.loads(marker.read_text())[0],str(self.project))
        self.assertIn('parent', clients)
        agent = next(c for c in clients if c.startswith('codex-'))
        subprocess.run([str(self.bin / 'tmux'), 'detach-client', '-s', '='+agent], env=self.env, check=True)
        self.wait_dashboard(proc, master)
        os.write(master,b'q')
        subprocess.run([str(self.bin / 'tmux'), 'detach-client', '-s', '=parent'], env=self.env, check=True)
        self.assertEqual(proc.wait(timeout=10),0)

    def test_fleet_without_arguments_still_opens_the_dashboard(self):
        proc, master = self.start()
        time.sleep(.2)
        self.assertIsNone(proc.poll())
        clients = subprocess.run([str(self.bin / 'tmux'), 'list-clients'],
                                 env=self.env, capture_output=True, text=True).stdout
        self.assertFalse(clients)
        os.write(master,b'q')
        self.assertEqual(proc.wait(timeout=10),0)

    def test_prefixed_executable(self):
        marker = self.fake_agent('codexq')
        proc, master = self.start('codexq', ['resume'])
        for _ in range(100):
            if marker.exists():
                break
            time.sleep(.05)
        self.assertEqual(json.loads(marker.read_text()), [str(self.project), ['--no-daemon','resume']])
        self.detach(proc, master)

    def test_prefixed_alias_and_function_preserve_arguments(self):
        marker = self.fake_agent('codex')
        (self.home / '.bashrc').write_text(
            "alias codexq='codex --profile vendor-q'\n"
            "claudevendor() { codex --profile vendor-c \"$@\"; }\n")
        for name, profile in [('codexq','vendor-q'), ('claudevendor','vendor-c')]:
            with self.subTest(name=name):
                if marker.exists(): marker.unlink()
                args = ['resume', 'value with spaces', "literal;$(echo nope)'quote"]
                proc, master = self.start(name,args)
                for _ in range(100):
                    if marker.exists(): break
                    time.sleep(.05)
                self.assertEqual(json.loads(marker.read_text()),
                                 [str(self.project), ['--profile', profile, *(['--no-daemon'] if name.startswith('codex') else []), *args]])
                self.detach(proc, master)
                # Keep each iteration's telemetry association unambiguous.
                subprocess.run([str(self.bin / 'tmux'),'kill-server'],env=self.env,check=True)

    def test_shared_daemon_state_uses_files_and_persists_a_binding(self):
        marker = self.fake_agent('codex')
        codex_home=self.home / '.codex'
        sessions=codex_home / 'sessions'
        sessions.mkdir(parents=True)
        path=sessions / 'rollout-fixture.jsonl'
        records=[json.loads(line) for line in (self.root / 'rollout-fixture.jsonl').read_text().splitlines()]
        thread_id='00000000-0000-0000-0000-000000000001'
        records[0]['payload'].update(id=thread_id,model_provider='openai')
        path.write_text(''.join(json.dumps(v)+'\n' for v in records))
        db=codex_home / 'state_5.sqlite'
        with sqlite3.connect(db) as c:
            c.execute('CREATE TABLE threads(id TEXT,rollout_path TEXT,model TEXT,model_provider TEXT,title TEXT,archived INTEGER,cwd TEXT,created_at INTEGER)')
            c.execute('INSERT INTO threads VALUES(?,?,?,?,?,?,?,?)',
                      (thread_id,str(path),'fixture-model','openai','File-backed task',0,str(self.project),int(time.time())))
        with sqlite3.connect(codex_home / 'thread_history_1.sqlite') as c:
            c.execute('CREATE TABLE thread_turns(thread_id TEXT,turn_id TEXT,root_turn_id TEXT,rollout_ordinal INTEGER,status TEXT,completed_at INTEGER)')
            c.execute('INSERT INTO thread_turns VALUES(?,?,?,?,?,?)',(thread_id,'turn','turn',1,'completed',int(time.time())-10))
        body=self.root / 'agent-body.sh'
        body.write_text(body.read_text().replace(str(self.root / 'rollout-fixture.jsonl'),str(db)).replace('sleep 60', 'exec 3<&-\nsleep 60'))
        proc,master=self.start('codex')
        for _ in range(100):
            if marker.exists():
                rows=self.snapshot()
                if rows and rows[0]['quota_status']=='recorded': break
            time.sleep(.05)
        else: self.fail('shared-daemon file association failed')
        self.assertEqual(rows[0]['state'],'IDLE')  # DB completed beats the earlier rollout start
        self.assertEqual(rows[0]['quota']['remaining_percent'],58)
        self.assertEqual(rows[0]['provider'],'openai')
        self.assertTrue(list((codex_home/'fleet-bindings').glob('*.json')))
        # The process binding survives an older created_at; no latest-thread guess.
        with sqlite3.connect(db) as c: c.execute('UPDATE threads SET created_at=10')
        self.assertEqual(self.snapshot()[0]['model'],'fixture-model')
        self.detach(proc,master)

    def resumed_status_fixture(self, draft='', session_id=None):
        marker=self.fake_agent('codex')
        home=self.home / '.codex'
        sessions=home / 'sessions'
        sessions.mkdir(parents=True)
        rollout=sessions / 'rollout-resumed.jsonl'
        records=[json.loads(l) for l in (self.root/'rollout-fixture.jsonl').read_text().splitlines()]
        sid='00000000-0000-0000-0000-000000000002'
        records[0]['payload'].update(id=sid,model_provider='openai')
        rollout.write_text(''.join(json.dumps(r)+'\n' for r in records))
        db=home / 'state_5.sqlite'
        with sqlite3.connect(db) as c:
            c.execute('CREATE TABLE threads(id TEXT,rollout_path TEXT,model TEXT,model_provider TEXT,title TEXT,archived INTEGER,cwd TEXT,created_at INTEGER)')
            c.execute('INSERT INTO threads VALUES(?,?,?,?,?,?,?,?)',(sid,str(rollout),'fixture-model','openai','Resumed task',0,str(self.project),10))
        events=self.root/'probe-commands.txt'
        helper=self.root/'interactive.py'
        helper.write_text("import sys,json\n" +
            "events="+repr(str(events))+"\n"+
            "card="+repr('Model: fixture-model\nModel provider: openai\nDirectory: '+str(self.project)+'\nSession: '+sid+'\n')+"\n"+
            "draft="+repr(draft)+"\n"+
            "def prompt():\n"+
            " if '\\n' in draft:sys.stdout.write('› '+draft+'\\x1b['+str(draft.count('\\n'))+'A\\r\\x1b[2C')\n"+
            " else:sys.stdout.write('› '+(draft or 'Ask Codex to do anything')+'\\r\\x1b['+str(2+len(draft))+'C')\n"+
            " sys.stdout.flush()\n"+
            "prompt()\n"+
            "for line in sys.stdin:\n command=line.strip()\n if not command:continue\n with open(events,'a') as f:f.write(command+'\\n')\n if command=='/status':\n  sys.stdout.write('\\r\\x1b[2K\\n'+card);prompt()\n")
        body=self.root/'agent-body.sh'
        body.write_text(body.read_text().replace(str(self.root/'rollout-fixture.jsonl'),str(db)).replace('sleep 60','python3 '+str(helper)))
        proc,master=self.start('codex',['resume', *([session_id] if session_id else [])])
        for _ in range(100):
            if marker.exists(): break
            time.sleep(.05)
        time.sleep(.1)
        return proc,master,events

    def test_unbound_resume_recovers_via_status_without_json_side_effects(self):
        proc,master,events=self.resumed_status_fixture()
        before=self.snapshot()
        self.assertEqual(before[0]['quota_status'],'session_unavailable')
        self.assertFalse(events.exists()) # --json never sends keys
        subprocess.run([str(self.bin/'tmux'),'detach-client','-s','='+before[0]['session']],env=self.env,check=True)
        self.wait_dashboard(proc,master)
        for _ in range(100):
            rows=self.snapshot()
            if rows and rows[0]['quota_status']=='recorded':break
            time.sleep(.05)
        else:self.fail('automatic /status did not bind the resumed session')
        self.assertEqual(events.read_text().splitlines(),['/status'])
        self.assertEqual(rows[0]['model'],'fixture-model')
        self.assertEqual(rows[0]['quota']['remaining_percent'],58)
        os.write(master,b'q')
        self.assertEqual(proc.wait(timeout=10),0)

    def test_status_probe_leaves_draft_input_untouched(self):
        proc,master,events=self.resumed_status_fixture('draft to keep')
        session=self.snapshot()[0]['session']
        subprocess.run([str(self.bin/'tmux'),'detach-client','-s','='+session],env=self.env,check=True)
        self.wait_dashboard(proc,master)
        time.sleep(.3)
        self.assertFalse(events.exists())
        pane=subprocess.check_output([str(self.bin/'tmux'),'capture-pane','-p','-t',self.snapshot()[0]['pane']],env=self.env,text=True)
        self.assertIn('draft to keep',pane)
        os.write(master,b'q')
        self.assertEqual(proc.wait(timeout=10),0)

    def test_status_probe_preserves_multiline_draft_with_blank_first_line(self):
        proc,master,events=self.resumed_status_fixture('\nexisting multiline draft')
        row=self.snapshot()[0]
        subprocess.run([str(self.bin/'tmux'),'detach-client','-s','='+row['session']],env=self.env,check=True)
        self.wait_dashboard(proc,master)
        time.sleep(.4)
        self.assertFalse(events.exists())
        pane=subprocess.check_output([str(self.bin/'tmux'),'capture-pane','-p','-t',row['pane']],env=self.env,text=True)
        self.assertIn('existing multiline draft',pane)
        os.write(master,b'q');self.assertEqual(proc.wait(timeout=10),0)

    def test_resume_revalidates_a_previous_thread_binding(self):
        proc,master,events=self.resumed_status_fixture(session_id='11111111-1111-1111-1111-111111111111')
        row=self.snapshot()[0]
        pid=int(subprocess.check_output([str(self.bin/'tmux'),'display-message','-p','-t',row['pane'],'#{pane_pid}'],env=self.env,text=True))
        ticks=int(Path('/proc/'+str(pid)+'/stat').read_text().rsplit(')',1)[1].split()[19])
        home=self.home/'.codex';old_id='11111111-1111-1111-1111-111111111111'
        records=[json.loads(l) for l in (home/'sessions'/'rollout-resumed.jsonl').read_text().splitlines()]
        records[0]['payload']['id']=old_id;records[1]['payload']['model']='old-thread-model'
        records[3]['payload']['rate_limits']['primary']['used_percent']=90
        old=home/'sessions'/'rollout-old.jsonl'
        old.write_text(''.join(json.dumps(r)+'\n' for r in records))
        with sqlite3.connect(home/'state_5.sqlite') as c:
            c.execute('INSERT INTO threads VALUES(?,?,?,?,?,?,?,?)',(old_id,str(old),'old-thread-model','openai','Old conversation',0,str(self.project),10))
        registry=home/'fleet-bindings';registry.mkdir(exist_ok=True)
        (registry/(str(pid)+'-'+str(ticks)+'.json')).write_text(json.dumps({'thread_id':old_id,'pid':pid,'start_ticks':ticks,'rollout_path':str(old)}))
        subprocess.run([str(self.bin/'tmux'),'detach-client','-s','='+row['session']],env=self.env,check=True)
        self.wait_dashboard(proc,master)
        for _ in range(100):
            current=self.snapshot()[0]
            if current['model']=='fixture-model':break
            time.sleep(.05)
        else:self.fail('resume kept showing its old thread')
        self.assertEqual(current['quota']['remaining_percent'],58)
        self.assertEqual(events.read_text().splitlines(),['/status'])
        os.write(master,b'q');self.assertEqual(proc.wait(timeout=10),0)

    def test_launcher_inherits_caller_environment_with_existing_tmux_server(self):
        marker=self.fake_agent('codex');value=self.root/'provider-env.txt'
        body=self.root/'agent-body.sh'
        body.write_text(body.read_text().replace('RECORD\nexec 3<',
            "with open("+repr(str(value))+",'w') as f:f.write(os.environ.get('FLEET_TEST_PROVIDER','missing'))\nRECORD\nexec 3<"))
        subprocess.run([str(self.bin/'tmux'),'new-session','-d','-s','preexisting','/bin/sleep','60'],
                       env=dict(self.env,FLEET_TEST_PROVIDER='old-provider'),check=True)
        self.env['FLEET_TEST_PROVIDER']='new-provider'
        proc,master=self.start('codex')
        for _ in range(100):
            if value.exists():break
            time.sleep(.05)
        self.assertEqual(value.read_text(),'new-provider')
        self.detach(proc,master)

    def test_json_reports_collection_errors_and_accepts_no_sessions(self):
        self.script('tmux',"#!/bin/sh\nprintf 'permission denied\\n' >&2\nexit 42\n")
        result=subprocess.run([str(BINARY),'--json'],env=self.env,capture_output=True,text=True)
        self.assertNotEqual(result.returncode,0)
        self.assertIn('permission denied',result.stderr)
        self.assertFalse(result.stdout)
        self.script('tmux',"#!/bin/sh\nprintf 'no sessions\\n' >&2\nexit 1\n")
        result=subprocess.run([str(BINARY),'--json'],env=self.env,capture_output=True,text=True)
        self.assertEqual(result.returncode,0)
        self.assertEqual(json.loads(result.stdout),[])

    def test_codex_task_falls_back_to_session_name_and_tracks_renames(self):
        marker=self.fake_agent('codex')
        sid='00000000-0000-0000-0000-000000000003'
        path=self.root/'rollout-fixture.jsonl'
        records=[json.loads(l) for l in path.read_text().splitlines()]
        records[0]['payload']['id']=sid
        path.write_text(''.join(json.dumps(r)+'\n' for r in records))
        home=self.home/'.codex'
        home.mkdir(parents=True)
        db=home/'state_5.sqlite'
        with sqlite3.connect(db) as c:
            c.execute('CREATE TABLE threads(id TEXT,name TEXT,title TEXT)')
            c.execute('INSERT INTO threads VALUES(?,?,?)',(sid,'Codex generated name','Original long prompt'))
        proc,master=self.start('codex')
        for _ in range(100):
            if marker.exists():break
            time.sleep(.05)
        self.assertEqual(self.snapshot()[0]['task'],'Build feature')
        completed={'type':'response_item','payload':{'type':'function_call','name':'update_plan',
                   'arguments':json.dumps({'plan':[{'step':'Build feature','status':'completed'}]})}}
        with path.open('a') as f:f.write(json.dumps(completed)+'\n')
        self.assertEqual(self.snapshot()[0]['task'],'Codex generated name')
        # A rename updates TASK even when the transcript does not change.
        with sqlite3.connect(db) as c:c.execute('UPDATE threads SET name=?',('Renamed session',))
        self.assertEqual(self.snapshot()[0]['task'],'Renamed session')
        self.detach(proc,master)

    def test_preview_preserves_terminal_colors_and_resets(self):
        self.env.pop('NO_COLOR',None)
        marker=self.fake_agent('codex')
        sequence=('\x1b[31mCOLOR_RED\x1b[0m '
                  '\x1b[38;5;202mCOLOR_INDEXED\x1b[0m '
                  '\x1b[38;2;12;34;56mCOLOR_RGB\x1b[0m\n'
                  '\x1b[32mCOLOR_GREEN_FIRST\nCOLOR_GREEN_NEXT\x1b[0m NORMAL_RESET\n'
                  '\x1b[48;5;17mCOLOR_BG\x1b[0m')
        body=self.root/'agent-body.sh'
        body.write_text(body.read_text().replace('sleep 60',"printf '%s\\n' '"+sequence+"'\nsleep 60"))
        subprocess.run([str(self.bin/'tmux'),'new-session','-d','-s','codex-colors','-c',str(self.project),str(self.bin/'codex')],env=self.env,check=True)
        for _ in range(100):
            if marker.exists():break
            time.sleep(.05)
        subprocess.run([str(self.bin/'tmux'),'new-session','-d','-s','dashboard','-x','180','-y','40',str(BINARY)],env=self.env,check=True)
        for _ in range(100):
            styled=subprocess.check_output([str(self.bin/'tmux'),'capture-pane','-p','-e','-t','dashboard:0.0'],env=self.env,text=True)
            if any(code+'COLOR_RED' in styled for code in ['\x1b[31m','\x1b[38;5;1m']):break
            time.sleep(.05)
        self.assertRegex(styled,'\x1b\\[(?:31|38;5;1)mCOLOR_RED')
        self.assertIn('\x1b[38;5;202mCOLOR_INDEXED',styled)
        self.assertIn('\x1b[38;2;12;34;56mCOLOR_RGB',styled)
        self.assertIn('COLOR_GREEN_NEXT\x1b[39m NORMAL_RESET',styled)
        self.assertIn('\x1b[48;5;17mCOLOR_BG',styled)

    def test_missing_cli_fails_before_opening_dashboard(self):
        env = dict(self.env, PATH=str(self.bin))
        result = subprocess.run([str(BINARY),'codex'], env=env,capture_output=True,text=True)
        self.assertNotEqual(result.returncode,0)
        self.assertIn('not installed or not in PATH',result.stderr)

    def test_help_and_unknown_commands_do_not_launch(self):
        help_result = subprocess.run([str(BINARY), '--help'], capture_output=True, text=True)
        self.assertIn('claude', help_result.stdout)
        result = subprocess.run([str(BINARY), 'unknown'], capture_output=True)
        self.assertNotEqual(result.returncode, 0)


if __name__ == '__main__':
    unittest.main()
