"""Verify scoped session continuity between two trusted Linux archives."""

import hashlib, json, os, pathlib, subprocess, sys, tarfile, tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread

name = 'soulsteads-harness'
old_archive, new_archive = map(pathlib.Path, sys.argv[1:])
old_prompt, new_prompt = 'Create the fixture receipt once.', 'Confirm the receipt was saved without writing it again.'
receipt_bytes = 'agent-harness-upgrade-é\n'.encode()
wire = []
def sha(b): return hashlib.sha256(b).hexdigest()

class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_): pass
    def do_POST(self):
        try:
            assert self.path == '/v1/chat/completions'
            req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            assert req['model'] == 'upgrade-fixture'
            idx = len(wire)
            wire.append(req)
            assert idx in (0, 1, 2)
            msgs=req['messages']
            turns=[m['content'] for m in msgs if m['role']=='user']
            if idx==0:
                assert turns==[old_prompt]
                msg={'role':'assistant','content':None,'tool_calls':[{'id':'write-once','type':'function','function':{'name':'write_file','arguments':json.dumps({'path':'receipt.txt','content':receipt_bytes.decode()})}}]}
            else:
                assert [m['content'] for m in msgs if m.get('tool_call_id')=='write-once']==['wrote 25 bytes']
                assert turns==([old_prompt] if idx==1 else [old_prompt,new_prompt])
                msg={'role':'assistant','content':'Old write recorded.' if idx==1 else 'Original write receipt remains.'}
            raw=json.dumps({'id':f'upgrade-{idx}','object':'chat.completion','created':1,'model':'upgrade-fixture','choices':[{'index':0,'message':msg,'finish_reason':'tool_calls' if idx==0 else 'stop'}],'usage':{'prompt_tokens':80,'completion_tokens':10,'total_tokens':90}}).encode()
            self.send_response(200); self.send_header('Content-Type','application/json'); self.send_header('Content-Length',str(len(raw))); self.end_headers(); self.wfile.write(raw)
        except Exception as e:
            self.server.errors.append(repr(e))
            self.send_error(500)

def put_archive(exe, archive):
    expected=[line.split()[0] for line in (archive.parent/'SHA256SUMS').read_text().splitlines() if line.split()[-1]==archive.name]
    assert expected==[sha(archive.read_bytes())]
    with tarfile.open(archive,'r:gz') as t:
        member=t.getmember(name)
        assert member.isfile() and member.mode==0o755
        raw=t.extractfile(member).read()
    staged=exe.with_suffix('.new')
    staged.write_bytes(raw); staged.chmod(0o755); staged.replace(exe)
    return sha(raw)

with tempfile.TemporaryDirectory(prefix='h7-archive-upgrade-') as d, ThreadingHTTPServer(('127.0.0.1',0),Provider) as srv:
    root=pathlib.Path(d); srv.errors=[]
    home=root/'data'; ws=root/'repo'; ws.mkdir()
    exe=root/name
    cfg=root/'config.toml'
    cfg.write_text(f'''[agent]
id="upgrade"
instructions="Use only the scoped fixture and do not repeat a completed write."
[provider]
base_url="http://127.0.0.1:{srv.server_port}/v1"
model="upgrade-fixture"
stream=false
[grants]
workspace="{ws}"
tools=["write_file"]
[limits]
deadline_secs=25
max_turns=3
max_tool_calls=2
''')
    th=Thread(target=srv.serve_forever,daemon=True); th.start()
    try:
        def cli(*args):
            c=subprocess.run([exe,'--home',home,'--config',cfg,*args],env={'HOME':d,'PATH':os.defpath},timeout=30,capture_output=True,text=True)
            assert c.returncode==0,(c.args,c.stdout,c.stderr,srv.errors)
            return c.stdout
        old_sha=put_archive(exe,old_archive)
        cli('run',old_prompt)
        history,=list((home/'agents/upgrade/sessions').glob('*.jsonl'))
        before=history.read_bytes()
        artifact=ws/'receipt.txt'
        assert artifact.read_bytes()==receipt_bytes
        metadata=artifact.stat()
        new_sha=put_archive(exe,new_archive)
        assert old_sha!=new_sha
        output=cli('show',history.stem)
        assert output.strip() and history.read_bytes()==before and len(wire)==2
        output=cli('run',new_prompt,'--session',history.stem)
        after=history.read_bytes()
        assert 'Original write receipt remains.' in output
        assert after.startswith(before) and len(after)>len(before)
        assert artifact.stat().st_mtime_ns==metadata.st_mtime_ns and artifact.read_bytes()==receipt_bytes
        attempts=[r for line in after.splitlines() if (r:=json.loads(line))['kind']=='tool_attempt']
        assert len(wire)==3 and len(attempts)==1 and attempts[0]['name']=='write_file' and not srv.errors
        print(json.dumps({'release_asset_used':False,'old_cli_sha256':old_sha,'new_cli_sha256':new_sha,'original_journal_sha256':sha(before),'original_bytes':len(before),'current_bytes':len(after),'stored_receipt_sha256':sha(receipt_bytes),'same_session':True,'writes':len(attempts),'offline_inspection_requests':0,'total_local_provider_requests':len(wire)}))
    finally:
        srv.shutdown()
        th.join()
