import contextlib, hashlib, json, os, pathlib, secrets, socket, subprocess, sys, tempfile, time

from loopback_http import open_loopback

binary, llama, large, small = sys.argv[1:]
def port():
    with socket.socket() as s:
        s.bind(('127.0.0.1',0))
        return s.getsockname()[1]
def ready(url):
    limit=time.monotonic()+85
    while time.monotonic()<limit:
        try:
            with open_loopback(url, timeout=3): return
        except OSError: time.sleep(.35)
    raise RuntimeError(f'Wait failed: {url}')
def kill(p):
    if p.poll() is None:
        p.terminate()
        try: p.wait(5)
        except subprocess.TimeoutExpired: p.kill(); p.wait(5)

with tempfile.TemporaryDirectory(prefix='h140-live-hints-') as td, contextlib.ExitStack() as scope:
    tmp=pathlib.Path(td)
    env={'HOME':td,'PATH':os.defpath}
    def launch(args,log,extra=None):
        with (tmp/log).open('w') as out:
            p=subprocess.Popen(args,env=env|(extra or {}),stdout=out,stderr=subprocess.STDOUT)
        scope.callback(kill,p)
        return p
    def model(mfile,alias,threads):
        mp=port()
        launch([llama,'--model',mfile,'--alias',alias,'--host','127.0.0.1','--port',str(mp),'--threads',str(threads),
                '--ctx-size','4096','--parallel','1','--jinja','--temp','0.1','--seed','42','--reasoning-budget','0',
                '--chat-template-kwargs','{"enable_thinking":false}'],alias+'.log')
        ready(f'http://127.0.0.1:{mp}/health')
        return f'http://127.0.0.1:{mp}/v1'
    large_url=model(large,'large-local',5)
    small_url=model(small,'small-local',3)
    tokens={a:secrets.token_hex(24) for a in ('delta','echo')}
    peers={}
    fixtures={'delta':('small-local',small_url,'RAVEN-802'),'echo':('large-local',large_url,'BIRCH-617')}
    for alias,(model_id,url,marker) in fixtures.items():
        ws=tmp/(alias+'-ws');ws.mkdir()
        (ws/'note.txt').write_text(marker+'\n')
        home=tmp/(alias+'-home');cfg=tmp/(alias+'.toml')
        pp=port()
        cfg.write_text(f'''[agent]
id="{alias}"
instructions="For the fixture you must call read_file with path note.txt before answering. Then report exactly the file contents. Do not guess without reading."
[provider]
base_url="{url}"
model="{model_id}"
stream=false
max_tokens=128
[grants]
workspace="{ws}"
tools=["read_file"]
[limits]
max_turns=4
max_tool_calls=2
deadline_secs=70
[a2a]
enabled=true
bind="127.0.0.1:{pp}"
token_env="A2A_PASS"
''')
        launch([binary,'--config',cfg,'--home',home,'a2a','serve'],alias+'.log',{'A2A_PASS':tokens[alias]})
        ready(f'http://127.0.0.1:{pp}/.well-known/agent-card.json')
        peers[alias]=(pp,home)
    ws=tmp/'lead-ws';ws.mkdir()
    def cli(route,approval,label):
        cg=tmp/(label+'.toml');hm=tmp/(label+'-home')
        cg.write_text(f'''[agent]
id="lead"
instructions="When asked to hand off a stated purpose, consult the operator preferences in the a2a_send peer description and choose its explicit peer alias. Pass this brief verbatim: Call read_file on note.txt, then reply with its exact marker. Do not guess without using the tool. Report the receipt or peer result. Always use a2a_send for this fixture."
[provider]
base_url="{large_url}"
model="large-local"
stream=false
max_tokens=192
[grants]
workspace="{ws}"
tools=["a2a_send"]
[limits]
max_turns=4
max_tool_calls=1
deadline_secs=100
[a2a_peers.delta]
address="127.0.0.1:{peers['delta'][0]}"
token_env="DELTA_TOKEN"
[a2a_peers.echo]
address="127.0.0.1:{peers['echo'][0]}"
token_env="ECHO_TOKEN"
[a2a_preferences]
research="{route}"
''')
        run=[binary,'--config',cg,'--home',hm,'run']
        if approval: run+=['--approve-ask']
        x=subprocess.run(run+['Hand off the research task to its preferred peer. Ask it to read note.txt and return the marker.'],env=env|{'DELTA_TOKEN':tokens['delta'],'ECHO_TOKEN':tokens['echo']},capture_output=True,text=True,timeout=110)
        j=list((hm/'agents/lead/sessions').glob('*.jsonl'))
        return x,[json.loads(s) for s in j[0].read_text().splitlines()] if j else []
    def histories(alias):
        return list((peers[alias][1]/'agents'/alias/'sessions').glob('*.jsonl'))
    for route in ['delta','echo']:
        x,records=cli(route,True,'lead-'+route)
        assert x.returncode==0,(x.stdout,x.stderr)
        attempts=[r for r in records if r['kind']=='tool_attempt']
        assert len(attempts)==1 and json.loads(attempts[0]['arguments'])['peer']==route,[(z.get('name'),z.get('arguments')) for z in attempts]
        receipt,=[r for r in records if r["kind"]=="tool_result" and r["attempt_id"]==attempts[0]["attempt_id"]]
        assert receipt['status']=='ok',receipt
        tid=json.loads(receipt['content'])['task_id']
        url=f'http://127.0.0.1:{peers[route][0]}/a2a'
        end=time.monotonic()+75
        while True:
            with open_loopback(
                url, timeout=10,
                data=json.dumps({'jsonrpc':'2.0','id':1,'method':'GetTask','params':{'id':tid}}).encode(),
                headers={'Content-Type':'application/json','a2a-version':'1.0','Authorization':'Bearer '+tokens[route]},
            ) as reply:
                row=json.load(reply)['result']
            if row['status']['state'] not in ('TASK_STATE_WORKING','TASK_STATE_SUBMITTED') or time.monotonic()>=end: break
            time.sleep(.3)
        assert row['status']['state']=='TASK_STATE_COMPLETED', row
        answer=''.join(part.get('text','') for a in row['artifacts'] for part in a['parts'])
        j,=histories(route)
        rows=[json.loads(s) for s in j.read_text().splitlines()]
        read_exact=any(a['kind']=='tool_result' and a['content'].strip()==fixtures[route][2] for a in rows)
        assert row['contextId']==rows[0]['session_id']
        print(json.dumps({'configured_hint':route,'observed_peer':route,'reviewer_model':fixtures[route][0],
                          'read_exact_fixture':read_exact,'receiver_answer_verified':answer.strip()==fixtures[route][2]}),flush=True)
    x,j=cli('echo',False,'lead-unapproved')
    assert 'operator approval' in x.stdout.lower() or any(r.get('status')=='denied' for r in j if r['kind']=='tool_result'),(x.stdout,x.stderr)
    assert len(histories('delta'))==len(histories('echo'))==1
    print(json.dumps({'unapproved_dispatches':0,'actual_harness_sha256':hashlib.sha256(pathlib.Path(binary).read_bytes()).hexdigest()}),flush=True)
