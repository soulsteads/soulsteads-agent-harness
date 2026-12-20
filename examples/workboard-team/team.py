"""Publish and check small, shareable Workboard team artifacts."""
import argparse
from contextlib import contextmanager
import hashlib
import http.client
import ipaddress
import json
import os
from pathlib import Path
import re
import stat
import sys
import time
from urllib import error, request
from urllib.parse import urlsplit

ROLES = ("implementation", "testing")
FILE_LIMIT = 2048
TOTAL_LIMIT = 4096
RESPONSE_LIMIT = 2 * 1024 * 1024
ISSUE = re.compile(r"[A-Z]{1,16}-[1-9][0-9]*")
ACTOR = re.compile(r"[A-Za-z0-9_-]{1,64}")
ENV_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
SUBMISSION = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
DIGEST = re.compile(r"[0-9a-f]{64}")


class Stop(Exception):
    """A condition an operator must reconcile before proceeding."""


def require(test, message):
    if not test:
        raise Stop(message)


def matches(pattern, value):
    return isinstance(value, str) and pattern.fullmatch(value) is not None


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def positive(value):
    return type(value) is int and value > 0


def fields(value, expected, label):
    require(isinstance(value, dict) and value.keys() == set(expected.split()), f"invalid {label} fields")


def origin(value):
    require(isinstance(value, str) and not any(ch.isspace() or ord(ch) < 32 for ch in value), "invalid Workboard origin")
    url = urlsplit(value)
    require(url.netloc and url.hostname and url.username is None and url.password is None and
            not url.query and not url.fragment and url.path in ("", "/") and "\\" not in value, "invalid Workboard origin")
    if url.scheme == "http":
        try:
            allowed = ipaddress.ip_address(url.hostname).is_loopback
        except ValueError:
            allowed = False
        require(allowed, "plain HTTP requires a numeric loopback address")
    else:
        require(url.scheme == "https", "the Workboard origin must use HTTPS")
    require(url.port is None or 0 < url.port <= 65535, "invalid Workboard port")
    return value.rstrip("/")


def relative_parts(value):
    require(isinstance(value, str) and len(value.encode("utf-8")) <= 240 and
            not any(ord(ch) < 32 or ch in "\\:" for ch in value), "invalid approved local path")
    parts = value.split("/")
    require(1 <= len(parts) <= 32 and all(part.strip() == part and part not in ("", ".", "..") for part in parts),
            "approved paths must be plan-relative")
    return parts


class NoRedirect(request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class Board:
    def __init__(self, board_origin, actor, key_env):
        self.origin = board_origin
        key = os.environ.get(key_env, "")
        require(key and key.isascii() and not any(ch.isspace() or ord(ch) < 32 for ch in key),
                "the selected Workboard credential environment variable is missing or invalid")
        self.auth = {"Authorization": "Bearer " + key, "Cache-Control": "no-cache, no-store"}
        self.opener = request.build_opener(request.ProxyHandler({}), NoRedirect())
        session = self.read("/api/session")
        require(session.get("agent", {}).get("id") == actor and session["agent"].get("active") is True,
                "Workboard credential does not authenticate the configured active actor")

    def read(self, path, command=None):
        headers = self.auth.copy()
        payload = None
        if command is not None:
            headers["Content-Type"] = "application/json"
            payload = json.dumps(command, ensure_ascii=True).encode()
        with self.opener.open(request.Request(self.origin + path, data=payload, headers=headers), timeout=8) as reply:
            raw = reply.read(RESPONSE_LIMIT + 1)
        require(len(raw) <= RESPONSE_LIMIT, "Workboard response exceeded the example limit")
        value = json.loads(raw)
        require(isinstance(value, dict), "expected a Workboard response object")
        return value

    def issue(self, key):
        return self.read("/api/issues/" + key)

    def command(self, op, **params):
        return self.read("/api/commands", {"op": op, **params})


class Plan:
    def __init__(self, path):
        # The plan and receipt files are operator-owned inputs.
        require(not path.is_symlink() and path.is_file(), "the operator plan must be a regular file")
        self.root = path.resolve().parent
        values = read_document(path)
        fields(values, "origin epic reviewer implementation testing", "plan")
        self.origin = origin(values["origin"])
        self.epic = values["epic"]
        self.reviewer = values["reviewer"]
        self.workers = {role: values[role] for role in ROLES}
        fields(self.epic, "key created_at actor path", "epic")
        fields(self.reviewer, "actor key_env", "reviewer")
        all_issues = [self.epic, *self.workers.values()]
        for child in self.workers.values():
            fields(child, "key created_at actor key_env path", "child")
        for item in all_issues:
            require(matches(ISSUE, item["key"]) and positive(item["created_at"]), "invalid issue identity")
            relative_parts(item["path"])
        for item in [self.reviewer, *self.workers.values()]:
            require(matches(ENV_NAME, item["key_env"]), "invalid credential reference")
        actors = [item["actor"] for item in all_issues] + [self.reviewer["actor"]]
        require(len(set(actors)) == 4 and all(matches(ACTOR, actor) for actor in actors),
                "the lead, two workers, and reviewer must use distinct valid identities")
        require(len({item["key"] for item in all_issues}) == 3 and
                all(item["key"].split("-")[0] == self.epic["key"].split("-")[0] for item in all_issues),
                "expected distinct issues from the same Workboard project")
        require(len({item["path"] for item in all_issues}) == 3, "approved local paths must differ")
        workspaces = [Path(item["path"]).parent for item in all_issues]
        require(all(left != right and left not in right.parents
                    for index, left in enumerate(workspaces)
                    for other, right in enumerate(workspaces) if index != other),
                "lead and worker artifact directories must be disjoint")

    def board(self, actor):
        return Board(self.origin, actor["actor"], actor["key_env"])


def read_document(path):
    with path.open("rb") as source:
        raw = source.read(16385)
    require(len(raw) <= 16384, "operator input exceeded 16 KiB")
    return json.loads(raw)


@contextmanager
def file_parent(root, path):
    parts = relative_parts(path)
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    directory = os.open(root, flags)
    try:
        for part in parts[:-1]:
            child = os.open(part, flags, dir_fd=directory)
            os.close(directory)
            directory = child
        yield directory, parts[-1]
    finally:
        os.close(directory)


def load_artifact(plan, item):
    with file_parent(plan.root, item["path"]) as (directory, filename):
        fd = os.open(filename, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
        with os.fdopen(fd, "rb") as source:
            before = os.fstat(source.fileno())
            require(stat.S_ISREG(before.st_mode) and before.st_nlink == 1 and 0 < before.st_size <= FILE_LIMIT,
                    "artifact must be a single-link regular file of at most 2 KiB")
            raw = source.read(FILE_LIMIT + 1)
            after = os.fstat(source.fileno())
            require(len(raw) == before.st_size == after.st_size and
                    before.st_mtime_ns == after.st_mtime_ns and before.st_ctime_ns == after.st_ctime_ns,
                    "artifact changed during the bounded read")
    return raw


def materialize(plan, raw):
    with file_parent(plan.root, plan.epic["path"]) as (directory, name):
        fd = os.open(name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=directory)
        try:
            with os.fdopen(fd, "wb") as target:
                target.write(raw)
        except BaseException:
            os.unlink(name, dir_fd=directory)
            raise


def check_issue(issue, fixed, parent):
    require(all(issue.get(field) == fixed[field] for field in ("key", "created_at")) and
            issue.get("assignee") == fixed["actor"] and (parent is None or issue.get("parent") == parent),
            "Workboard issue incarnation, parent, or assignment changed")


def artifact_name(item):
    return Path(item["path"]).name


def recorded_bytes(issue, child):
    submission = issue["submission"]
    evidence = submission["evidence"]
    name = artifact_name(child)
    require(submission["actor"] == child["actor"] and len(evidence) == 1 and evidence[0]["reference"] == name,
            "child receipt actor or evidence path changed")
    raw = evidence[0]["summary"].encode("utf-8")
    require(0 < len(raw) <= FILE_LIMIT and raw.decode("utf-8").strip(), "invalid inline child artifact")
    require(submission.get("artifact") == {"version": 1, "files": [{"path": name, "sha256": digest(raw)}]},
            "child inline evidence and manifest digest differ")
    return raw


def publication_receipt(board, issue, child, revision, raw):
    submission = issue.get("submission")
    require(issue.get("state") == "in_review" and issue.get("revision") == revision + 1 and submission and
            submission["revision"] == issue["revision"] and matches(SUBMISSION, submission["id"]) and not issue.get("review"),
            "no exact pending publication was found")
    require(raw == recorded_bytes(issue, child), "owning publication does not match the local artifact")
    return {
        "status": "published_pending_review", "origin": board.origin, "issue": issue["key"],
        "created_at": issue["created_at"], "actor": child["actor"], "parent": issue["parent"],
        "submission": submission["id"], "revision": submission["revision"], "path": artifact_name(child),
        "sha256": digest(raw), "bytes": len(raw),
    }


def publish(plan, role, revision, receipt_only):
    require(positive(revision), "publish requires the positive revision of the worker's claim")
    child = plan.workers[role]
    board = plan.board(child)
    raw = load_artifact(plan, child)
    body = raw.decode("utf-8")
    require(body.strip(), "publish requires nonempty shareable UTF-8 evidence")

    returned_id = None
    if not receipt_only:
        current = board.command("issue_get", key=child["key"])["issue"]
        check_issue(current, child, plan.epic["key"])
        lease = current.get("lease") or {}
        require(current.get("revision") == revision and current.get("state") == "in_progress" and
                not current.get("submission") and lease.get("token") and lease.get("expires_at", 0) > time.time(),
                "publish requires the exact current revision and live lease of the assigned role")
        name = artifact_name(child)
        try:
            response = board.command(
                "issue_submit", key=child["key"], expected_revision=revision, lease_token=lease["token"],
                summary="Scoped team contribution", evidence=[{"reference": name, "summary": body}],
                artifact={"version": 1, "files": [{"path": name, "sha256": digest(raw)}]},
            )
            returned_id = response.get("submission", {}).get("id")
        except error.HTTPError as exc:
            if exc.code < 500:
                raise Stop(f"Workboard refused publication with HTTP {exc.code}; inspect the owning issue") from None
        except (OSError, ValueError, http.client.HTTPException, Stop):
            pass

    try:
        issue = board.issue(child["key"])["issue"]
        check_issue(issue, child, plan.epic["key"])
        receipt = publication_receipt(board, issue, child, revision, raw)
        require(returned_id is None or receipt["submission"] == returned_id,
                "command and owning publication identify different submissions")
        return receipt
    except (KeyError, TypeError, ValueError, OSError, http.client.HTTPException, Stop):
        raise Stop("publication unconfirmed; inspect Workboard and use --receipt-only for a read-only reconciliation") from None


def confirmed_children(plan, board, receipts):
    context = board.issue(plan.epic["key"])
    check_issue(context["issue"], plan.epic, None)
    require(context["issue"].get("kind") == "epic", "parent must be an epic")
    children = {row["key"]: row for row in context["children"]}
    confirmed = {}
    for role, child in plan.workers.items():
        receipt = receipts[role]
        fields(receipt, "status origin issue created_at actor parent submission revision path sha256 bytes", "publication receipt")
        require(receipt["status"] == "published_pending_review" and receipt["origin"] == board.origin and
                receipt["issue"] == child["key"] and receipt["created_at"] == child["created_at"] and
                receipt["actor"] == child["actor"] and receipt["parent"] == plan.epic["key"] and
                receipt["path"] == artifact_name(child) and matches(SUBMISSION, receipt["submission"]) and
                positive(receipt["revision"]) and matches(DIGEST, receipt["sha256"]),
                "receipt does not match the operator-pinned child and Workboard origin")
        issue = children.get(child["key"])
        require(issue is not None, "required child is missing from the epic")
        check_issue(issue, child, plan.epic["key"])
        submission = issue.get("submission") or {}
        review = issue.get("review") or {}
        require(issue["state"] == "done" and submission.get("id") == receipt["submission"] and
                submission.get("revision") == receipt["revision"] and review.get("approved") is True and
                review.get("submission_id") == receipt["submission"] and review.get("actor") == plan.reviewer["actor"],
                "required child is no longer current, independently approved, and closed")
        raw = recorded_bytes(issue, child)
        require(digest(raw) == receipt["sha256"] and len(raw) == receipt["bytes"], "required child bytes do not match the pinned receipt")
        confirmed[role] = raw
    require(sum(map(len, confirmed.values())) <= TOTAL_LIMIT, "aggregate inline contribution limit exceeded")
    return context["issue"], confirmed


def stage(plan, receipts):
    board = plan.board(plan.reviewer)
    parent, contributions = confirmed_children(plan, board, receipts)
    require(parent["state"] == "in_progress" and not parent.get("submission"), "stage requires the active unsubmitted lead issue")
    raw = contributions["implementation"]
    materialize(plan, raw)
    return {"status": "staged", "issue": parent["key"], "path": plan.epic["path"],
            "bytes": len(raw), "sha256": digest(raw)}


def check_review(plan, receipts, submission_id, revision):
    require(matches(SUBMISSION, submission_id) and positive(revision), "invalid expected parent submission or revision")
    board = plan.board(plan.reviewer)
    parent, _ = confirmed_children(plan, board, receipts)
    submission = parent.get("submission") or {}
    require(parent["state"] == "in_review" and not parent.get("review") and parent["revision"] == revision and
            submission.get("id") == submission_id and submission.get("revision") == revision and
            submission.get("actor") == plan.epic["actor"], "the exact parent review is not pending")
    expected = {
        item["issue"]: f"submission {item['submission']} sha256 {item['sha256']}"
        for item in receipts.values()
    }
    evidence = submission.get("evidence", [])
    require(len(evidence) == len(expected) and {e["reference"]: e["summary"] for e in evidence} == expected,
            "parent evidence must cite the exact current child submissions and digests")
    raw = load_artifact(plan, plan.epic)
    require(submission.get("artifact") == {
        "version": 1, "files": [{"path": artifact_name(plan.epic), "sha256": digest(raw)}],
    }, "parent local artifact does not match the submitted manifest")
    return {"status": "checked_review_pending", "issue": parent["key"], "revision": revision,
            "submission": submission_id, "sha256": digest(raw)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--plan", type=Path, required=True, help="operator-owned plan with fixed paths and credential references")
    commands = parser.add_subparsers(dest="command", required=True)
    publish_cmd = commands.add_parser("publish", help="publish one exact worker artifact, leaving it pending review")
    publish_cmd.add_argument("role", choices=ROLES)
    publish_cmd.add_argument("--revision", type=int, required=True, help="expected live issue revision from the worker claim")
    publish_cmd.add_argument("--receipt-only", action="store_true", help="confirm an existing exact publication without retrying")
    for name in ("stage", "check-review"):
        command = commands.add_parser(name)
        for role in ROLES:
            command.add_argument(f"--{role}-receipt", type=Path, required=True)
        if name == "check-review":
            command.add_argument("--submission", required=True)
            command.add_argument("--revision", type=int, required=True)
    args = parser.parse_args()
    try:
        plan = Plan(args.plan)
        if args.command == "publish":
            result = publish(plan, args.role, args.revision, args.receipt_only)
        else:
            receipts = {role: read_document(getattr(args, f"{role}_receipt")) for role in ROLES}
            result = (stage(plan, receipts) if args.command == "stage" else
                      check_review(plan, receipts, args.submission, args.revision))
        print(json.dumps(result, sort_keys=True))
    except Stop as exc:
        parser.exit(1, f"Stopped: {exc}\n")
    except error.HTTPError as exc:
        parser.exit(1, f"Stopped: Workboard returned HTTP {exc.code}\n")
    except (KeyError, AttributeError, TypeError, ValueError, OSError, http.client.HTTPException):
        parser.exit(1, "Stopped: invalid input, unavailable Workboard, or inaccessible artifact\n")


if __name__ == "__main__":
    main()
