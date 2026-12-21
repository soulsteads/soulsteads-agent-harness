"""Transport checks using a disposable HTTP peer and synthetic data only."""
import contextlib
import http.server
import threading
import unittest
from unittest.mock import patch

from real_a2a_patch import ready


@contextlib.contextmanager
def peer():
    requests = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            requests.append(self.path)
            if self.path == "/redirect":
                self.send_response(302)
                self.send_header("Location", "/never-contacted")
            elif self.path == "/loading" and requests.count(self.path) == 1:
                self.send_response(503)
            else:
                self.send_response(204)
            self.end_headers()

        def do_POST(self):
            data = self.rfile.read(int(self.headers["Content-Length"]))
            requests.append((self.path, self.headers.get("X-Fixture"), data))
            if self.path == "/redirect":
                self.send_response(307)
                self.send_header("Location", "/never-contacted")
                self.end_headers()
            else:
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b'{"fixture":"ok"}')

    with http.server.HTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", requests
        finally:
            server.shutdown()
            thread.join()


class LoopbackHTTPTests(unittest.TestCase):
    def setUp(self):
        # Interdict the ambient opener before it can send anything, including on RED.
        guard = patch(
            "urllib.request.OpenerDirector.open", side_effect=AssertionError("ambient opener was used")
        )
        guard.start()
        self.addCleanup(guard.stop)

    def test_ready_contacts_local_peer_without_ambient_url_opener(self):
        with peer() as (url, requests):
            ready(url + "/health")
            self.assertEqual(requests, ["/health"])

    def test_ready_refuses_even_a_local_redirect(self):
        with peer() as (url, requests):
            with self.assertRaisesRegex(ValueError, "redirect"):
                ready(url + "/redirect")
            self.assertEqual(requests, ["/redirect"])

    def test_ready_retries_status_503_during_local_startup(self):
        with peer() as (url, requests):
            ready(url + "/loading")
            self.assertEqual(requests, ["/loading", "/loading"])

    def test_ready_refuses_nonliteral_or_nonloopback_before_connecting(self):
        invalid = (
            "http://192.0.2.1:9/health",    # documentation-only IP, must not be contacted
            "http://localhost:9/health",    # do not resolve hostnames
            "http://127.1:9/health",        # reject shorthand
            "https://127.0.0.1:9/health",   # only fixture HTTP is supported
            "http://127.0.0.1:0/health",    # explicit valid port required
            "http://127.0.0.1:65536/health",
        )
        with patch("socket.create_connection", side_effect=AssertionError("unexpected connection")):
            for url in invalid:
                with self.subTest(url=url), self.assertRaisesRegex(ValueError, "loopback"):
                    ready(url)

    def test_post_preserves_synthetic_body_and_headers(self):
        from loopback_http import open_loopback

        with peer() as (url, requests):
            with open_loopback(url + "/a2a", timeout=2, data=b'{"id":1}',
                               headers={"X-Fixture": "harmless"}) as reply:
                self.assertEqual(reply.read(), b'{"fixture":"ok"}')
            self.assertEqual(requests, [("/a2a", "harmless", b'{"id":1}')])

    def test_post_does_not_forward_synthetic_body_on_redirect(self):
        from loopback_http import open_loopback

        with peer() as (url, requests):
            with self.assertRaisesRegex(ValueError, "redirect"):
                with open_loopback(url + "/redirect", timeout=2, data=b'{}'):
                    self.fail("redirect was accepted")
            self.assertEqual(requests, [("/redirect", None, b'{}')])


if __name__ == "__main__":
    unittest.main()
