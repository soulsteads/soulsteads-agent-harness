"""Disposable TLS OAuth authorization-code fixture. No external endpoints or accounts.

Run: python3 tests/mcp_oauth_code_fixture.py /path/to/soulsteads-harness
Requires Python 3 and OpenSSL. Every credential is generated per run and never printed.
"""
import base64, hashlib, http.client, json, os, pathlib, select, signal, ssl, subprocess, tempfile, threading, uuid, urllib.parse, sys
from http.server import ThreadingHTTPServer, BaseHTTPRequestHandler
binary = sys.argv[1]
os.environ.pop('SOULSTEADS_HARNESS_CONFIG', None)
with tempfile.TemporaryDirectory(prefix='hroad88code-') as root:
    p = pathlib.Path(root)

    def openssl(*args):
        assert subprocess.run(['openssl', *args], cwd=p, capture_output=True).returncode == 0
    openssl('req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-keyout', 'ca.key', '-out', 'ca.pem', '-days', '1', '-subj', '/CN=Fixture CA', '-addext', 'basicConstraints=critical,CA:TRUE')
    openssl('req', '-newkey', 'rsa:2048', '-nodes', '-keyout', 'srv.key', '-out', 'srv.csr', '-subj', '/CN=localhost')
    (p / 'ext').write_text('subjectAltName=IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n')
    openssl('x509', '-req', '-in', 'srv.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key', '-CAcreateserial', '-out', 'srv.pem', '-days', '1', '-extfile', 'ext')
    token = f'access_{uuid.uuid4()}+/='
    refresh = f'refresh_{uuid.uuid4()}'
    checker = f'check_{uuid.uuid4()}'
    code = f'authorization_{uuid.uuid4()}'
    fd = os.open(p / 'checker', os.O_CREAT | os.O_WRONLY | os.O_EXCL, 384)
    with os.fdopen(fd, 'w') as f:
        f.write(checker)
    state = {'paths': [], 'auth': None, 'mode': 'good'}

    class H(BaseHTTPRequestHandler):

        def log_message(self, *args):
            pass

        def response(self, status, body, headers=()):
            self.send_response(status)
            payload = json.dumps(body).encode()
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            for k, v in headers:
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(payload)

        def do_GET(self):
            state['paths'].append(self.path)
            assert not self.headers.get('Authorization')
            if self.path == '/resource-meta':
                return self.response(200, {'resource': base + '/mcp', 'authorization_servers': [base + '/issuer'], 'scopes_supported': ['files:read']})
            if self.path == '/issuer-meta':
                return self.response(200, {'issuer': base + '/issuer', 'authorization_endpoint': base + '/authorize', 'token_endpoint': base + '/token', 'revocation_endpoint': base + '/revoke', 'introspection_endpoint': base + '/introspect', 'code_challenge_methods_supported': ['S256'], 'response_types_supported': ['code'], 'grant_types_supported': ['authorization_code', 'refresh_token'], 'authorization_response_iss_parameter_supported': state['mode'] != 'unsupported_issuer', 'token_endpoint_auth_methods_supported': ['none']})
            return self.response(404, {})

        def do_POST(self):
            state['paths'].append(self.path)
            form = {k: v[0] for k, v in urllib.parse.parse_qs(self.rfile.read(int(self.headers['Content-Length'])).decode()).items()}
            if self.path == '/token':
                assert self.headers.get('Authorization') is None and self.headers.get('Cookie') is None
                request = state['auth']
                verifier = form.pop('code_verifier')
                assert 43 <= len(verifier) <= 128 and request['code_challenge'] == base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).decode().rstrip('=')
                assert form == {'grant_type': 'authorization_code', 'code': code, 'client_id': 'public-fixture', 'redirect_uri': request['redirect_uri'], 'resource': base + '/mcp'}
                if state['mode'] == 'token_redirect':
                    return self.response(307, {}, [('Location', base + '/never')])
                if state['mode'] == 'token_reflection':
                    return self.response(400, {'error': code + token + refresh + verifier})
                return self.response(200, {'access_token': token, 'refresh_token': refresh, 'token_type': 'Bearer'})
            if self.path == '/introspect':
                assert self.headers.get('Authorization') == 'Bearer ' + checker and form == {'token_type_hint': 'access_token', 'token': token}
                return self.response(200, {'active': True, 'iss': base + '/issuer', 'aud': base + '/mcp', 'sub': 'wrong' if state['mode'] == 'wrong_account' else 'fixture-account', 'client_id': 'public-fixture', 'scope': 'files:read', 'token_type': 'Bearer', 'exp': 4102444800})
            return self.response(404, {})
    server = ThreadingHTTPServer(('127.0.0.1', 0), H)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(p / 'srv.pem', p / 'srv.key')
    server.socket = ctx.wrap_socket(server.socket, server_side=True)
    base = 'https://127.0.0.1:' + str(server.server_port)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    (p / 'pins').write_text(f'resource="{base}/mcp"\nresource_metadata="{base}/resource-meta"\nissuer="{base}/issuer"\nissuer_metadata="{base}/issuer-meta"\nauthorization_endpoint="{base}/authorize"\ntoken_endpoint="{base}/token"\nrevocation_endpoint="{base}/revoke"\nscopes=["files:read"]\n[introspection]\nendpoint="{base}/introspect"\nclient_id="public-fixture"\nsubject="fixture-account"\n')
    modes = ['good', 'wrong_host', 'wrong_path', 'wrong_state', 'wrong_issuer', 'duplicate_state', 'denied', 'wrong_account', 'token_redirect', 'token_reflection', 'unsupported_issuer', 'cancelled']
    for mode in modes:
        state.update(mode=mode, paths=[], auth=None)
        cmd = [binary, 'mcp-oauth-qualify', '--pins', p / 'pins', '--ca-file', p / 'ca.pem', '--authorize', '--introspection-bearer-file', p / 'checker']
        process = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        captured = b''
        if mode != 'unsupported_issuer':
            for _ in range(2):
                assert select.select([process.stderr], [], [], 8)[0] or captured, f'issuer link missing: {mode}'
                captured += process.stderr.readline()
            line = captured.decode().splitlines()[-1]
            u = urllib.parse.urlsplit(line)
            assert line.startswith(base + '/authorize?')
            auth = {key: v[0] for key, v in urllib.parse.parse_qs(u.query).items()}
            assert auth['response_type'] == 'code' and auth['client_id'] == 'public-fixture' and (auth['scope'] == 'files:read') and (auth['resource'] == base + '/mcp') and (auth['code_challenge_method'] == 'S256')
            redirect = urllib.parse.urlsplit(auth['redirect_uri'])
            assert redirect.hostname == '127.0.0.1' and redirect.path == '/oauth/callback'
            state['auth'] = auth
            if mode == 'cancelled':
                process.send_signal(signal.SIGINT)
            else:
                callback = {'state': auth['state'], 'iss': base + '/issuer', 'code': code}
                if mode == 'wrong_state':
                    callback['state'] = 'unexpected'
                if mode == 'wrong_issuer':
                    callback['iss'] = base + '/elsewhere'
                if mode == 'denied':
                    callback.pop('code')
                    callback['error'] = 'access_denied'
                query = urllib.parse.urlencode(callback)
                if mode == 'duplicate_state':
                    query += '&state=' + auth['state']
                browser = http.client.HTTPConnection(redirect.hostname, redirect.port, timeout=5)
                browser.request('GET', ('/wrong' if mode == 'wrong_path' else redirect.path) + '?' + query, headers={'Host': 'localhost' if mode == 'wrong_host' else redirect.netloc})
                response = browser.getresponse()
                browser_output = response.read()
                assert response.getheader('Referrer-Policy') == 'no-referrer'
                assert all((s.encode() not in browser_output for s in [token, refresh, checker, code]))
                browser.close()
        stdout, stderr = process.communicate(timeout=8)
        stderr = captured + stderr
        assert all((s.encode() not in stdout + stderr for s in [token, refresh, checker, code])), 'credential in output'
        assert (process.returncode == 0) == (mode == 'good'), f'wrong status for {mode}'
        expected = ['/resource-meta', '/issuer-meta']
        if mode in ['good', 'wrong_account', 'token_redirect', 'token_reflection']:
            expected.append('/token')
        if mode in ['good', 'wrong_account']:
            expected.append('/introspect')
        assert state['paths'] == expected, f'wrong endpoints visited for {mode}'
        if mode == 'good':
            result = json.loads(stdout)
            assert result['authorization_code_verified'] and result['token_binding_verified'] and (not result['tools_dispatched'])
    server.shutdown()
    print(f'{len(modes)} synthetic CLI scenarios passed: S256 exchange + exact token binding, 11 fail-closed cases, no secret output or MCP dispatch.')
