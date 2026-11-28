# Read pinned public documentation

`extras/pinned_web.py` is an optional stdio MCP peer for Linux with Python 3.10 or later and a system CA store. It uses the Python standard library. Copy the helper from the source archive to an operator-controlled path. A harness config without this MCP server makes no requests through it.

Create a JSON catalog at an operator-controlled path. Keep the helper and catalog outside the agent's writable workspace. Use short source IDs whose names help the model choose relevant documentation. For example:

```json
{
  "tomllib": "https://raw.githubusercontent.com/python/cpython/8183fa5e3f78ca6ab862de7fb8b14f3d929421e0/Doc/library/tomllib.rst",
  "graphlib": "https://raw.githubusercontent.com/python/cpython/8183fa5e3f78ca6ab862de7fb8b14f3d929421e0/Doc/library/graphlib.rst"
}
```

Calculate the catalog digest with `sha256sum /absolute/path/to/sources.json`. Add this stanza to the isolated agent's config:

```toml
[[mcp_servers]]
name = "docs"
transport = "stdio"
command = "/usr/bin/python3"
args = ["-I", "-B", "/absolute/path/to/pinned_web.py", "/absolute/path/to/sources.json", "REPLACE_WITH_SHA256"]

[mcp_servers.tools]
read_source = "allow"
```

The digest covers the exact catalog bytes and is part of the MCP arguments that the harness pins on session resume. When deliberately changing sources, review the new catalog and digest and use the existing grant-change workflow or a fresh session. The server lists one tool, `mcp__docs__read_source`, with the configured IDs. Tool arguments contain only one ID. Unknown IDs and extra arguments are rejected before DNS or HTTP.

The helper accepts HTTPS paths on DNS hostnames and uses one direct TLS connection to a checked public IPv4 address. TLS verifies the original hostname. The request uses a fixed GET and fixed headers. Redirects, compressed responses, credentials and query strings in catalog URLs, and non-UTF-8 or unsupported media types are refused. System CA paths are used directly. The helper uses no proxy, cookies, netrc, ambient authentication or client certificate. Leave the MCP environment pass-through empty.

Each read has a five-second deadline, including DNS, and an 8 KiB UTF-8 excerpt cap. The helper bounds the deadline from outside the request worker. Malformed headers, ambiguous framing and incomplete bodies with a declared length are refused. The result includes the selected ID, pinned URL, excerpt SHA-256, a truncation flag and untrusted source text. Confirm citations against the returned text. The digest identifies the excerpt, and the source may change when using a mutable URL. The model and the session journal receive the excerpt through the existing MCP result path. The harness continues to record MCP calls as having unknown effect while in flight. Cancellation closes the owned MCP peer and its worker, while a public server may have already received the GET.

The installed control fixture covers ID and argument refusal, catalog mismatch, the unconfigured path, private and special-use DNS answers, a stalled resolver, redirects, fixed headers, invalid response framing, UTF-8 truncation and interruption after request dispatch. General search, HTML extraction, browser actions and authenticated websites remain outside this helper's scope.

See the [recorded pinned-web qualification](QUALIFICATION.md#pinned-web).

From the source tree, run the loopback controls with Python 3 and OpenSSL, or use `--public` to retrieve the pinned example documentation with the scripted loopback model:

```sh
python3 tests/pinned_web_fixture.py /path/to/installed/soulsteads-harness /path/to/new/control-evidence
python3 tests/pinned_web_fixture.py /path/to/installed/soulsteads-harness /path/to/new/public-evidence --public
```

### Verify citations offline

Pass the installed journey's single-run CLI capture, its pinned catalog and the citation packet to the verifier. The script reads local files and exits with status 1 if any citation fails.

```sh
python3 tests/fixtures/verify_pinned_citations.py \
  public-evidence/public/CLI.jsonl \
  public-evidence/public/sources.json \
  public-evidence/public/CITATIONS.json
```

The JSON packet has a nonempty `citations` array. Each entry carries `source_id`, `url` and `excerpt_sha256` from the run. Use `quote` for a literal substring of the recorded excerpt. Use `paraphrase` with a separate verbatim `support` passage for a restatement. A citation cannot combine the two forms.

The verifier matches the attempt and result in the completed run, checks the catalog URL and recomputes the digest of the UTF-8 excerpt. It reports the matched attempt ID and whether the source excerpt was bounded by the helper. Quote matching preserves whitespace and markup. Paraphrase receipts report `semantic_support: not_assessed`, so the reader can compare the wording with the cited passage. The verifier assumes the operator supplies the actual CLI capture and catalog.
