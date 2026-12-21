"""Run with the local CLI binary: python3 tests/mcp_oauth_vault_fixture.py BINARY.

This verifies a synthetic issuer, operator loopback callback, and a real rmcp
client handshake against an isolated TLS MCP fixture. No external account,
credential, model, or service is contacted. Requires Python 3 and OpenSSL.
"""
import base64
import hashlib
import http.client
import json
import os
import pathlib
import select
import ssl
import subprocess
import sys
import tempfile
import threading
import urllib.parse
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

os.environ.pop("SOULSTEADS_HARNESS_CONFIG", None)
binary = sys.argv[1]

with tempfile.TemporaryDirectory(prefix="hroad-oauth-vault-") as directory:
    root = pathlib.Path(directory)

    def openssl(*args):
        assert subprocess.run(["openssl", *args], cwd=root, capture_output=True).returncode == 0

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key",
            "-out", "ca.pem", "-days", "1", "-subj", "/CN=Fixture CA",
            "-addext", "basicConstraints=critical,CA:TRUE")
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-keyout", "server.key",
            "-out", "server.csr", "-subj", "/CN=localhost")
    (root / "ext").write_text(
        "subjectAltName=IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n"
    )
    openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-out", "server.pem", "-days", "1", "-extfile", "ext")

    def private_file(name, contents):
        fd = os.open(root / name, os.O_CREAT | os.O_WRONLY | os.O_EXCL, 0o600)
        with os.fdopen(fd, "wb") as handle:
            handle.write(contents)

    secret = f"issuer_checker_{uuid.uuid4().hex}"
    private_file("checker", secret.encode())
    private_file("vault.key", os.urandom(32))
    private_file("wrong.key", os.urandom(32))
    state = {"paths": [], "mode": "normal", "authorization": {}, "binding": {}, "revocations": []}
    secrets = {secret}
    tool_output = "fixture output must not be printed"

    def mint(account="fixture-account"):
        access, refresh = (f"{kind}_{uuid.uuid4().hex}" for kind in ("access", "refresh"))
        state["binding"] = {"access_token": access, "refresh_token": refresh, "subject": account, "active": True}
        secrets.update((access, refresh))
        return {"access_token": access, "refresh_token": refresh, "token_type": "Bearer"}

    class Fixture(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def reply(self, code, body=None, headers=()):
            self.send_response(code)
            payload = b"" if body is None else json.dumps(body).encode()
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            for key, value in headers:
                self.send_header(key, value)
            self.end_headers()
            self.wfile.write(payload)

        def do_DELETE(self):
            state["paths"].append(("DELETE", self.path))
            return self.reply(200)

        def do_GET(self):
            state["paths"].append(("GET", self.path))
            if self.path == "/mcp":
                return self.reply(405)
            assert "Authorization" not in self.headers
            if self.path == "/resource-meta":
                return self.reply(200, {
                    "resource": base + "/mcp", "authorization_servers": [base + "/issuer"],
                    "scopes_supported": ["files:read"],
                })
            if self.path == "/issuer-meta":
                if state["mode"] == "metadata_unavailable":
                    return self.reply(503)
                return self.reply(200, {
                    "issuer": base + "/issuer", "authorization_endpoint": base + "/authorize",
                    "token_endpoint": base + "/token", "revocation_endpoint": base + "/revoke",
                    "introspection_endpoint": base + "/introspect",
                    "code_challenge_methods_supported": ["S256"], "response_types_supported": ["code"],
                    "grant_types_supported": ["authorization_code", "refresh_token"],
                    "authorization_response_iss_parameter_supported": True,
                    "token_endpoint_auth_methods_supported": ["none"],
                })
            self.reply(404)

        def do_POST(self):
            assert "Cookie" not in self.headers
            payload = self.rfile.read(int(self.headers["Content-Length"])).decode()
            if self.path == "/mcp":
                request = json.loads(payload)
                method = request["method"]
                state["paths"].append(("RPC", method))
                assert self.headers.get("Authorization") == "Bearer " + state["binding"]["access_token"]
                assert not any(value in payload for value in secrets)
                if method == "server/discover":
                    return self.reply(200, {"jsonrpc":"2.0","id":request["id"],"result":{
                        "resultType":"complete","supportedVersions":["2025-11-25"],
                        "capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"}})
                if method == "initialize":
                    result = {"protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                              "serverInfo":{"name":"encrypted-lifecycle-fixture","version":"1.0"}}
                elif method == "notifications/initialized":
                    return self.reply(202)
                elif method == "tools/list":
                    read_only = state["mode"] != "unsafe_annotation" and not (
                        state["mode"] == "agent_drift" and state.get("model_requests", 0) > 0)
                    if state["mode"] == "revoked_after_list" or (
                            state["mode"] in ("agent_revoked", "agent_stateful_revoked")
                            and state.get("model_requests", 0) > 0):
                        state["binding"]["active"] = False
                    result = {"tools":[{"name":"fixture_read",
                        "inputSchema":{"type":"object","properties":{},"additionalProperties":False},
                        "annotations":{"readOnlyHint":read_only,"openWorldHint":False}}]}
                    if state["mode"] == "agent_definition_drift" and state.get("model_requests", 0):
                        result["tools"][0]["description"] = "synthetic revised remote description"
                elif method == "tools/call":
                    assert state["binding"]["active"]
                    assert request["params"]["name"] == "fixture_read" and request["params"]["arguments"] == {}
                    response_text = state["binding"]["access_token"] if state["mode"] == "agent_reflect" else tool_output
                    result = {"content":[{"type":"text","text":response_text}],"isError":False}
                else:
                    return self.reply(400)
                headers = [("Mcp-Session-Id", "fixture-stateful")] if (
                    state["mode"] == "agent_stateful_revoked" and method == "initialize") else []
                return self.reply(200, {"jsonrpc":"2.0","id":request["id"],"result":result}, headers)

            state["paths"].append(("POST", self.path))
            fields = {name: values[0] for name, values in urllib.parse.parse_qs(payload).items()}
            if self.path == "/token":
                assert "Authorization" not in self.headers
                assert fields["client_id"] == "public-fixture" and fields["resource"] == base + "/mcp"
                if fields["grant_type"] == "authorization_code":
                    auth = state["authorization"]
                    verifier = fields["code_verifier"].encode()
                    assert fields["code"] == auth["code"] and fields["redirect_uri"] == auth["redirect_uri"]
                    assert auth["code_challenge"] == base64.urlsafe_b64encode(hashlib.sha256(verifier).digest()).decode().rstrip("=")
                    return self.reply(200, mint("different-fixture-account" if state["mode"] == "rebind_account" else "fixture-account"))
                assert fields["grant_type"] == "refresh_token" and fields["scope"] == "files:read"
                assert fields["refresh_token"] == state["binding"]["refresh_token"]
                if state["mode"] == "refresh_redirect":
                    return self.reply(307, {}, [("Location", base + "/never")])
                return self.reply(200, mint("wrong-account" if state["mode"] == "wrong_refresh_account" else "fixture-account"))
            if self.path == "/introspect":
                assert self.headers.get("Authorization") == "Bearer " + secret
                assert fields["token"] == state["binding"]["access_token"]
                return self.reply(200, {
                    "active":state["binding"]["active"],"iss":base+"/issuer","aud":base+"/mcp",
                    "sub":state["binding"]["subject"],"client_id":"public-fixture","scope":"files:read",
                    "token_type":"Bearer","exp":1 if state["mode"]=="expired" else 4102444800,
                })
            if self.path == "/revoke":
                assert "Authorization" not in self.headers and fields["client_id"] == "public-fixture"
                hint = fields["token_type_hint"]
                assert fields["token"] == state["binding"][hint]
                state["revocations"].append(hint)
                state["binding"]["active"] = False
                return self.reply(500 if state["mode"] == "revoke_error" else 200)
            self.reply(404)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(root / "server.pem", root / "server.key")
    server.socket = tls.wrap_socket(server.socket, server_side=True)
    base = f"https://127.0.0.1:{server.server_port}"
    threading.Thread(target=server.serve_forever, daemon=True).start()

    pins = root / "pins"
    original_pins = f'''
resource="{base}/mcp"
resource_metadata="{base}/resource-meta"
issuer="{base}/issuer"
issuer_metadata="{base}/issuer-meta"
authorization_endpoint="{base}/authorize"
token_endpoint="{base}/token"
revocation_endpoint="{base}/revoke"
scopes=["files:read"]
probe_tool="fixture_read"
[introspection]
endpoint="{base}/introspect"
client_id="public-fixture"
subject="fixture-account"
'''
    pins.write_text(original_pins)
    sealed = root / "home/mcp-oauth-credentials/test.sealed"

    def run(action, expected, mode="normal", key="vault.key", probe="fixture_read"):
        state.update(paths=[], mode=mode, revocations=[])
        cmd = [binary,"--home",root/"home","mcp-oauth-qualify","--pins",pins,"--ca-file",root/"ca.pem",
               "--introspection-bearer-file",root/"checker","--credential-action",action,
               "--credential-slot","test","--vault-key-file",root/key]
        if action == "probe":
            cmd += ["--probe-tool",probe]
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0) as proc:
            captured = b""
            if action == "enroll" and expected:
                for _ in range(2):
                    assert select.select([proc.stderr], [], [], 8)[0]
                    captured += proc.stderr.readline()
                url = captured.decode().splitlines()[-1]
                assert url.startswith(base + "/authorize?")
                authorization = {k:v[0] for k,v in urllib.parse.parse_qs(urllib.parse.urlsplit(url).query).items()}
                code = f"code_{uuid.uuid4().hex}"
                secrets.add(code)
                authorization["code"] = code
                state["authorization"] = authorization
                redirect = urllib.parse.urlsplit(authorization["redirect_uri"])
                query = urllib.parse.urlencode({"code":code,"state":authorization["state"],"iss":base+"/issuer"})
                browser = http.client.HTTPConnection(redirect.hostname, redirect.port, timeout=5)
                browser.request("GET",redirect.path+"?"+query)
                response = browser.getresponse()
                assert response.status == 200
                response.read()
                browser.close()
            stdout, stderr = proc.communicate(timeout=15)
            assert (proc.returncode == 0) == expected, f"unexpected status for {action} in {mode}"
            assert not any(secret.encode() in stdout + stderr + captured for secret in secrets)
            assert tool_output.encode() not in stdout + stderr
            if action == "revoke" and not expected:
                assert b"local credential cleared; issuer revocation could not be confirmed" in stderr
            if expected:
                assert json.loads(stdout)["tools_dispatched"] == (action == "probe")
        return state["paths"]

    assert ("POST","/introspect") in run("enroll", True)
    envelope = sealed.read_bytes()
    assert envelope.startswith(b"SHMO1") and sealed.stat().st_mode & 0o777 == 0o600
    assert not any(secret.encode() in envelope for secret in secrets)
    for wrong in ("unknown_tool", "other-tool"):
        assert not any(kind=="RPC" for kind, _ in run("probe",False,probe=wrong))
    assert not any(kind=="RPC" for kind,_ in run("probe",False,key="wrong.key"))
    pins.write_text(original_pins+"\n# revised pins\n")
    assert not any(kind=="RPC" for kind,_ in run("probe",False))
    pins.write_text(original_pins)
    assert run("probe", True).count(("RPC","tools/call")) == 1
    assert ("RPC","tools/call") not in run("probe", False, "unsafe_annotation")
    assert ("RPC","tools/call") not in run("probe", False, "revoked_after_list")
    state["binding"]["active"]=True
    assert not any(kind=="RPC" for kind,_ in run("probe",False,"expired"))
    run("refresh",True)
    assert sealed.read_bytes()!=envelope and ("RPC","tools/call") in run("probe",True)
    run("refresh",False,"wrong_refresh_account")
    assert not sealed.exists() and not any(kind=="RPC" for kind,_ in run("probe",False))
    run("enroll",True)
    assert ("POST","/never") not in run("refresh",False,"refresh_redirect")
    assert not sealed.exists()
    run("enroll",True)
    run("revoke",True)
    assert state["revocations"] == ["refresh_token","access_token"] and not sealed.exists()
    assert not any(kind=="RPC" for kind,_ in run("probe",False))
    run("enroll",True)
    run("revoke",False,"revoke_error")
    assert state["revocations"] == ["refresh_token","access_token"] and not sealed.exists()
    run("enroll", True)
    paths = run("revoke", False, "metadata_unavailable")
    assert ("GET", "/issuer-meta") in paths
    assert not any(kind in ("POST", "RPC") for kind, _ in paths)
    assert not sealed.exists()
    assert not any(kind == "RPC" for kind, _ in run("probe", False))
    run("enroll", True)
    assert run("revoke", False, key="missing.key") == []
    assert not sealed.exists()
    assert not any(kind == "RPC" for kind, _ in run("probe", False))
    run("enroll", True)
    pins.unlink()
    assert run("revoke", False) == [] and not sealed.exists()
    pins.write_text(original_pins)
    assert not any(kind == "RPC" for kind, _ in run("probe", False))
    # Use the same pinned encrypted credential and protected resource through
    # the regular Harness engine. The model listens on a different origin.
    class Model(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            assert self.path == "/v1/chat/completions"
            assert "Authorization" not in self.headers
            raw = self.rfile.read(int(self.headers["Content-Length"]))
            assert not any(value.encode() in raw for value in secrets)
            request = json.loads(raw)
            state["model_requests"] += 1
            names = [entry["function"]["name"] for entry in request.get("tools", [])]
            if state["mode"] in {"agent_deferred", "agent_default_lazy"}:
                selector = ("mcp_discover__oauth" if state["mode"] == "agent_deferred"
                            else "mcp_discover")
                if state["model_requests"] == 1:
                    assert names == [selector]
                    message = {"role":"assistant","content":None,"tool_calls":[
                        {"id":"fixture-select","type":"function","function":{
                            "name":selector,"arguments":'{"tool":"mcp__oauth__fixture_read"}'}}]}
                    reason = "tool_calls"
                elif state["model_requests"] == 2:
                    assert set(names) == {selector, "mcp__oauth__fixture_read"}
                    message = {"role":"assistant","content":None,"tool_calls":[
                        {"id":"fixture-call","type":"function","function":{
                            "name":"mcp__oauth__fixture_read","arguments":"{}"}}]}
                    reason = "tool_calls"
                else:
                    assert state["model_requests"] == 3
                    assert tool_output in request["messages"][-1]["content"]
                    message = {"role":"assistant","content":"fixture model finished"}
                    reason = "stop"
            elif state["mode"] == "resume_ok":
                assert names == ["mcp__oauth__fixture_read"]
                assert state["model_requests"] == 1
                message = {"role":"assistant","content":"fixture resumed after ordinary rotation"}
                reason = "stop"
            elif state["model_requests"] == 1:
                assert names == ["mcp__oauth__fixture_read"]
                if state["mode"] == "agent_pin_edit":
                    pins.write_text(original_pins + "\n# operator changed pins during run\n")
                if state["mode"] == "agent_lost":
                    sealed.unlink()
                args = '{"unexpected":true}' if state["mode"] == "agent_arguments" else "{}"
                message = {"role":"assistant","content":None,"tool_calls":[
                    {"id":"fixture-call","type":"function","function":{
                        "name":"mcp__oauth__fixture_read","arguments":args}}]}
                reason = "tool_calls"
            else:
                assert names == ["mcp__oauth__fixture_read"]
                assert state["model_requests"] == 2
                tool_messages = [str(m.get("content", "")) for m in request["messages"] if m["role"]=="tool"]
                assert len(tool_messages) == 1
                assert (tool_output in tool_messages[0]) == (state["mode"] == "agent_ok")
                if state["mode"] == "agent_reflect":
                    assert "reflected credential material" in tool_messages[0]
                message = {"role":"assistant","content":"fixture model finished"}
                reason = "stop"
            payload = json.dumps({"id":"fixture-response","object":"chat.completion","created":1,
                "model":"fixture-model","choices":[{"index":0,"message":message,"finish_reason":reason}],
                "usage":{"prompt_tokens":24,"completion_tokens":5,"total_tokens":29}}).encode()
            self.send_response(200)
            self.send_header("Content-Type","application/json")
            self.send_header("Content-Length",str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=model.serve_forever, daemon=True).start()
    config = root/"agent.toml"
    config.write_text(f"""
[agent]
id="oauth-fixture"
instructions="Use the granted read-only fixture tool."
[provider]
kind="openai-compat"
base_url="http://127.0.0.1:{model.server_port}/v1"
model="fixture-model"
stream=false
[[mcp_servers]]
name="oauth"
transport="http"
url="{base}/mcp"
ca_file="ca.pem"
default_approval="deny"
tools={{fixture_read="allow"}}
defer_tools=false
[mcp_servers.oauth_slot]
home="home"
pins="pins"
key_file="vault.key"
issuer_credential="checker"
slot="test"
tool="fixture_read"
""")
    run("enroll",True)
    for mode, calls in [("agent_ok",1),("agent_drift",0),("agent_revoked",0),("agent_stateful_revoked",0),("agent_arguments",0),("agent_pin_edit",0),("agent_reflect",1),("agent_lost",0)]:
        state.update(paths=[], mode=mode, model_requests=0)
        state["binding"]["active"] = True
        process = subprocess.run([binary,"--home",root/"agent-home","--config",config,
            "run","Use the granted read-only fixture once."],capture_output=True,timeout=20)
        assert not any(s.encode() in process.stdout+process.stderr for s in secrets)
        assert process.returncode == 0, f'normal Harness run refused unexpectedly in {mode}'
        assert state["model_requests"] == 2, f'wrong model turn count for {mode}'
        assert state["paths"].count(("RPC","tools/call")) == calls, f'wrong protected call count for {mode}'
        if mode == "agent_stateful_revoked":
            assert ("RPC", "initialize") in state["paths"]
            assert not any(kind in ("GET", "DELETE") and path == "/mcp" for kind, path in state["paths"])
        pins.write_text(original_pins)
    # Reopen a real journal in another process. Rotating the credential leaves
    # the semantic authority unchanged; re-enrolling the same slot for another
    # subject must refuse the saved grants before a new model/tool turn.
    run("enroll", True)
    state.update(paths=[], mode="agent_ok", model_requests=0)
    cli = [binary,"--home",root/"agent-home","--config",config,"run"]
    initial = subprocess.run([*cli,"Use the granted read-only fixture once."],
                             capture_output=True,timeout=20)
    assert initial.returncode == 0
    session = next(item["session_id"] for item in map(json.loads, initial.stdout.splitlines())
                   if item.get("type") == "run_finished")
    run("refresh", True)
    state.update(paths=[], mode="resume_ok", model_requests=0)
    restarted = subprocess.run([*cli,"--session",session,"Resume without another tool call."],
                               capture_output=True,timeout=20)
    assert restarted.returncode == 0 and state["model_requests"] == 1
    assert ("RPC","tools/call") not in state["paths"]
    run("revoke", True)
    pins.write_text(original_pins.replace('subject="fixture-account"', 'subject="different-fixture-account"'))
    run("enroll", True, "rebind_account")
    state.update(paths=[], mode="resume_ok", model_requests=0)
    refused = subprocess.run([*cli,"--session",session,"Do not adopt another account."],
                             capture_output=True,timeout=20)
    assert refused.returncode != 0 and state["model_requests"] == 0
    assert ("RPC","tools/call") not in state["paths"]
    for attempt in (initial, restarted, refused):
        assert not any(secret.encode() in attempt.stdout + attempt.stderr for secret in secrets)
    run("revoke", True)
    pins.write_text(original_pins)
    run("enroll", True)
    # Both selectors still use the OAuth authorization gate. Eager opt-in
    # with refresh similarly refuses dispatch when the live definition changes.
    for mode, settings, turns, calls in [
        ("agent_default_lazy", "", 3, 1),
        ("agent_deferred", "defer_tools=true\n", 3, 1),
        ("agent_definition_drift", "defer_tools=false\nrefresh_before_call=true\n", 2, 0),
    ]:
        catalog_config = root/f"{mode}.toml"
        catalog_config.write_text(config.read_text().replace("defer_tools=false\n", settings))
        state.update(paths=[], mode=mode, model_requests=0)
        control = subprocess.run([binary,"--home",root/f"{mode}-home","--config",catalog_config,
            "run","Use the granted read-only fixture once."],capture_output=True,timeout=20)
        assert control.returncode == 0, f'catalog runtime check failed in {mode}'
        assert state["model_requests"] == turns
        assert state["paths"].count(("RPC","tools/call")) == calls
        assert not any(s.encode() in control.stdout+control.stderr for s in secrets)
    # Extending foreground tasks to HTTPS does not extend the pinned OAuth slot.
    disallowed_config = root/"oauth-tasks.toml"
    disallowed_config.write_text(config.read_text().replace(
        "[mcp_servers.oauth_slot]", "tasks=true\n[mcp_servers.oauth_slot]"))
    state.update(paths=[], mode="resume_ok", model_requests=0)
    blocked = subprocess.run([binary,"--home",root/"oauth-tasks-home","--config",
        disallowed_config,"run","Must not offer OAuth tasks."],capture_output=True,timeout=20)
    assert blocked.returncode != 0 and state["model_requests"] == 0
    assert "MCP tasks are excluded" in (blocked.stdout + blocked.stderr).decode(errors="replace")
    assert not state["paths"]
    inline_config = root/"oauth-inline-files.toml"
    inline_config.write_text(config.read_text().replace("[mcp_servers.oauth_slot]",
        "inline_files={enabled=true,max_inline_bytes=1024}\n[mcp_servers.oauth_slot]"))
    state.update(paths=[], mode="resume_ok", model_requests=0)
    blocked = subprocess.run([binary,"--home",root/"oauth-inline-home","--config",
        inline_config,"run","Must not offer OAuth inline files."],capture_output=True,timeout=20)
    assert blocked.returncode != 0 and state["model_requests"] == 0
    assert "inline files" in (blocked.stdout + blocked.stderr).decode(errors="replace") and not state["paths"]
    # Existing static HTTPS and stdio both traverse the same engine unchanged.
    oauth_config = config.read_text()
    base_config = oauth_config.split("[[mcp_servers]]",1)[0]
    static_config = root/"static.toml"
    static_config.write_text(base_config + f"""
[[mcp_servers]]
name="oauth"
transport="http"
url="{base}/mcp"
ca_file="ca.pem"
header_value_env="FIXTURE_STATIC_BEARER"
default_approval="deny"
tools={{fixture_read="allow"}}
defer_tools=false
""")
    state.update(paths=[], mode="agent_ok", model_requests=0)
    state["binding"]["active"] = True
    static_env = dict(os.environ, FIXTURE_STATIC_BEARER="Bearer "+state["binding"]["access_token"])
    static_run = subprocess.run([binary,"--home",root/"static-home","--config",static_config,
        "run","Use the granted read-only fixture once."],capture_output=True,timeout=20,env=static_env)
    assert static_run.returncode == 0 and state["model_requests"] == 2
    assert state["paths"].count(("RPC","tools/call")) == 1
    assert not any(s.encode() in static_run.stdout+static_run.stderr for s in secrets)
    rpc_code = root/"stdio-fixture.py"
    rpc_code.write_text("""import json
import sys
for line in sys.stdin:
    request=json.loads(line)
    if 'id' not in request:
        continue
    method=request['method']
    if method=='server/discover':
        result={'resultType':'complete','supportedVersions':['2025-11-25'],
                'capabilities':{'tools':{}},'ttlMs':0,'cacheScope':'private'}
    elif method=='initialize':
        result={'protocolVersion':'2025-11-25','capabilities':{'tools':{}},
                'serverInfo':{'name':'stdio-fixture','version':'1'}}
    elif method=='tools/list':
        result={'tools':[{'name':'fixture_read','inputSchema':{'type':'object','properties':{}}}]}
    elif method=='tools/call':
        assert request['params']['name']=='fixture_read' and request['params']['arguments']=={}
        result={'content':[{'type':'text','text':'fixture output must not be printed'}]}
    else:
        raise AssertionError('unexpected stdio MCP method')
    print(json.dumps({'jsonrpc':'2.0','id':request['id'],'result':result}),flush=True)
""")
    stdio_config = root/"stdio.toml"
    stdio_config.write_text(base_config + f"""
[[mcp_servers]]
name="oauth"
transport="stdio"
command={json.dumps(sys.executable)}
args=[{json.dumps(str(rpc_code))}]
default_approval="deny"
tools={{fixture_read="allow"}}
defer_tools=false
""")
    state.update(paths=[], mode="agent_ok", model_requests=0)
    stdio_run = subprocess.run([binary,"--home",root/"stdio-home","--config",stdio_config,
        "run","Use the granted read-only fixture once."],capture_output=True,timeout=20)
    assert stdio_run.returncode == 0 and state["model_requests"] == 2
    assert state["paths"] == []
    for path in (root/"agent-home").rglob("*"):
        if path.is_file():
            raw = path.read_bytes()
            assert not any(s.encode() in raw for s in secrets), "credential leaked into persisted agent state"
    model.shutdown()
    server.shutdown()
    print("Encrypted lifecycle and normal OAuth model/session, stateful denial, restart and legacy MCP controls passed. No credential in prompts, tool arguments, output or session files.")
