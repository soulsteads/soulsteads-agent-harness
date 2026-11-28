"""Shared response and HTTP helpers for installed scripted fixtures."""

from http.server import BaseHTTPRequestHandler

MODEL = "nh6-scripted"
SOCKET_TIMEOUT = 8


def response(message, usage=None):
    result = {"model": MODEL, "choices": [{"message": {"role": "assistant", **message},
              "finish_reason": "tool_calls" if "tool_calls" in message else "stop"}]}
    if usage is not None:
        result["usage"] = usage
    return result


class ScriptedRequestHandler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def setup(self):
        self.request.settimeout(SOCKET_TIMEOUT)
        super().setup()
