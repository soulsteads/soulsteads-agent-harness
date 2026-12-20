"""Direct HTTP for fixtures that bind their peers to 127.0.0.1."""
from contextlib import contextmanager
from http.client import HTTPConnection
import re


class LoopbackRefused(ValueError):
    """An endpoint or response was refused by the loopback-only policy."""


@contextmanager
def open_loopback(url, *, timeout, data=None, headers=None):
    """Open a GET or POST to a literal, explicitly ported fixture endpoint."""
    # Match the raw authority so URL normalization cannot admit another spelling.
    match = re.fullmatch(r"http://127\.0\.0\.1:([1-9][0-9]{0,4})(/[^\s\x00-\x1f\x7f#]*)", url)
    if not match or int(match[1]) > 65535:
        raise LoopbackRefused("Expected a literal loopback HTTP URL at 127.0.0.1 with an explicit port")
    # HTTPConnection connects straight to this address; no ambient proxy or redirect handler.
    conn = HTTPConnection("127.0.0.1", int(match[1]), timeout=timeout)
    try:
        conn.request("GET" if data is None else "POST", match[2], body=data, headers=headers or {})
        with conn.getresponse() as response:
            if 300 <= response.status < 400:
                raise LoopbackRefused(f"Refusing loopback HTTP redirect ({response.status})")
            if not 200 <= response.status < 300:
                # Readiness probes may retry while a local service is still loading.
                raise OSError(f"Loopback HTTP returned status {response.status}")
            yield response
    finally:
        conn.close()