"""asc_testflight.py: build polling, localization upsert, external group validation and Beta review submission."""

import http.server
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.parse

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import asc_testflight  # noqa: E402


class FakeAscState:
    def __init__(self):
        self.apps = [{"id": "app-1", "type": "apps", "attributes": {"bundleId": "com.peakpassvpn.ppvpn"}}]
        self.groups = [
            {
                "id": "grp-internal",
                "type": "betaGroups",
                "attributes": {"name": "App Store Connect Users", "isInternalGroup": True},
            },
            {
                "id": "grp-ext-1",
                "type": "betaGroups",
                "attributes": {"name": "Closed Beta", "isInternalGroup": False},
            },
            {
                "id": "grp-ext-2",
                "type": "betaGroups",
                "attributes": {"name": "VIP Testers", "isInternalGroup": False},
            },
        ]
        self.prereleases = [
            {"id": "prv-086", "type": "preReleaseVersions", "attributes": {"version": "0.8.6", "platform": "IOS"}},
        ]
        # Sequence of processing states returned on successive /v1/builds polls.
        self.processing_sequence = ["VALID"]
        self.builds = [
            {
                "id": "bld-569",
                "version": "569",
                "expired": False,
                "externalBuildState": "READY_FOR_BETA_SUBMISSION",
            },
            {
                "id": "bld-570",
                "version": "570",
                "expired": False,
                "externalBuildState": "READY_FOR_BETA_SUBMISSION",
            },
        ]
        self.localizations = {}  # build_id -> list of {"id", "locale", "whatsNew"}
        self.attached_groups = {}  # build_id -> list of group IDs
        self.review_submissions = []
        self.conflict_on_review = False
        self.unprocessable_review_code = None
        self.requests = []
        self._poll_count = 0

    def current_processing(self):
        idx = min(self._poll_count, len(self.processing_sequence) - 1)
        self._poll_count += 1
        return self.processing_sequence[idx]


class FakeAscHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_json(self, status, payload):
        raw = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def read_json(self):
        length = int(self.headers.get("Content-Length", "0"))
        return json.loads(self.rfile.read(length)) if length else {}

    def check_auth(self):
        auth = self.headers.get("Authorization", "")
        if not auth.startswith("Bearer ") or auth.count(".") != 2:
            self.send_json(401, {"errors": [{"code": "NOT_AUTHORIZED"}]})
            return False
        return True

    def do_GET(self):
        if not self.check_auth():
            return
        state: FakeAscState = self.server.state
        parsed = urllib.parse.urlsplit(self.path)
        query = dict(urllib.parse.parse_qsl(parsed.query))
        state.requests.append(("GET", parsed.path, query))

        if parsed.path == "/v1/apps":
            bundle = query.get("filter[bundleId]")
            items = [a for a in state.apps if not bundle or a["attributes"]["bundleId"] == bundle]
            self.send_json(200, {"data": items})
            return

        if parsed.path == "/v1/betaGroups":
            self.send_json(200, {"data": state.groups})
            return

        if parsed.path == "/v1/preReleaseVersions":
            ver = query.get("filter[version]")
            items = [p for p in state.prereleases if not ver or p["attributes"]["version"] == ver]
            self.send_json(200, {"data": items})
            return

        if parsed.path == "/v1/builds":
            proc = state.current_processing()
            if proc == "MISSING":
                self.send_json(200, {"data": [], "included": []})
                return
            want_ver = query.get("filter[version]")
            data, included = [], []
            for b in state.builds:
                if want_ver and b["version"] != want_ver:
                    continue
                det_id = f"det-{b['id']}"
                data.append({
                    "id": b["id"],
                    "type": "builds",
                    "attributes": {
                        "version": b["version"],
                        "expired": b["expired"],
                        "processingState": proc,
                    },
                    "relationships": {
                        "buildBetaDetail": {"data": {"type": "buildBetaDetails", "id": det_id}},
                    },
                })
                included.append({
                    "id": det_id,
                    "type": "buildBetaDetails",
                    "attributes": {"externalBuildState": b["externalBuildState"]},
                })
            self.send_json(200, {"data": data, "included": included})
            return

        parts = parsed.path.strip("/").split("/")
        if len(parts) == 4 and parts[:2] == ["v1", "builds"] and parts[3] == "betaBuildLocalizations":
            build_id = parts[2]
            locs = [
                {"id": item["id"], "type": "betaBuildLocalizations",
                 "attributes": {"locale": item["locale"], "whatsNew": item["whatsNew"]}}
                for item in state.localizations.get(build_id, [])
            ]
            self.send_json(200, {"data": locs})
            return

        if len(parts) == 4 and parts[:2] == ["v1", "builds"] and parts[3] == "buildBetaDetail":
            build_id = parts[2]
            b = next(item for item in state.builds if item["id"] == build_id)
            self.send_json(200, {
                "data": {
                    "id": f"det-{build_id}",
                    "type": "buildBetaDetails",
                    "attributes": {"externalBuildState": b["externalBuildState"]},
                },
            })
            return

        self.send_json(404, {"errors": [{"code": "NOT_FOUND", "detail": parsed.path}]})

    def do_POST(self):
        if not self.check_auth():
            return
        state: FakeAscState = self.server.state
        parsed = urllib.parse.urlsplit(self.path)
        body = self.read_json()
        state.requests.append(("POST", parsed.path, body))

        if parsed.path == "/v1/betaBuildLocalizations":
            build_id = body["data"]["relationships"]["build"]["data"]["id"]
            attrs = body["data"]["attributes"]
            entry = {
                "id": f"loc-{len(state.localizations.get(build_id, [])) + 1}",
                "locale": attrs["locale"],
                "whatsNew": attrs["whatsNew"],
            }
            state.localizations.setdefault(build_id, []).append(entry)
            self.send_json(201, {"data": {"id": entry["id"], "type": "betaBuildLocalizations", "attributes": attrs}})
            return

        parts = parsed.path.strip("/").split("/")
        if len(parts) == 5 and parts[:2] == ["v1", "builds"] and parts[3:] == ["relationships", "betaGroups"]:
            build_id = parts[2]
            gids = [item["id"] for item in body["data"]]
            state.attached_groups.setdefault(build_id, []).extend(gids)
            self.send_response(204)
            self.end_headers()
            return

        if parsed.path == "/v1/betaAppReviewSubmissions":
            build_id = body["data"]["relationships"]["build"]["data"]["id"]
            b = next(item for item in state.builds if item["id"] == build_id)
            if state.conflict_on_review:
                b["externalBuildState"] = "IN_BETA_REVIEW"
                self.send_json(409, {"errors": [{"code": "ENTITY_ERROR.RELATIONSHIP.INVALID"}]})
                return
            if state.unprocessable_review_code:
                self.send_json(422, {
                    "errors": [{
                        "status": "422",
                        "code": state.unprocessable_review_code,
                        "title": "Cannot submit build for Beta App Review",
                        "detail": "Another build is already in review.",
                    }],
                })
                return
            state.review_submissions.append(build_id)
            b["externalBuildState"] = "WAITING_FOR_BETA_REVIEW"
            self.send_json(201, {"data": {"id": "sub-1", "type": "betaAppReviewSubmissions"}})
            return

        self.send_json(404, {"errors": [{"code": "NOT_FOUND", "detail": parsed.path}]})

    def do_PATCH(self):
        if not self.check_auth():
            return
        state: FakeAscState = self.server.state
        parsed = urllib.parse.urlsplit(self.path)
        body = self.read_json()
        state.requests.append(("PATCH", parsed.path, body))

        parts = parsed.path.strip("/").split("/")
        if len(parts) == 3 and parts[:2] == ["v1", "betaBuildLocalizations"]:
            loc_id = parts[2]
            for entries in state.localizations.values():
                for entry in entries:
                    if entry["id"] == loc_id:
                        entry["whatsNew"] = body["data"]["attributes"]["whatsNew"]
                        self.send_json(200, {"data": {"id": loc_id, "type": "betaBuildLocalizations"}})
                        return
        self.send_json(404, {"errors": [{"code": "NOT_FOUND"}]})


class AscTestFlightTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._key_dir = tempfile.TemporaryDirectory()
        key_path = pathlib.Path(cls._key_dir.name, "key.p8")
        subprocess.run(
            ["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", str(key_path)],
            check=True,
            capture_output=True,
        )
        cls.private_key = key_path.read_text()

    @classmethod
    def tearDownClass(cls):
        cls._key_dir.cleanup()

    def setUp(self):
        self.state = FakeAscState()
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), FakeAscHandler)
        self.server.state = self.state
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.old_api = asc_testflight.API
        asc_testflight.API = f"http://127.0.0.1:{self.server.server_port}"
        self.saved_env = {k: os.environ.get(k) for k in ("ASC_KEY_ID", "ASC_ISSUER_ID", "ASC_KEY_P8", "ASC_EXTERNAL_GROUPS")}
        os.environ["ASC_KEY_ID"] = "KEYTEST123"
        os.environ["ASC_ISSUER_ID"] = "issuer-uuid"
        os.environ["ASC_KEY_P8"] = self.private_key
        os.environ.pop("ASC_EXTERNAL_GROUPS", None)

    def tearDown(self):
        asc_testflight.API = self.old_api
        self.server.shutdown()
        self.server.server_close()
        for k, v in self.saved_env.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v

    def invoke(self, argv):
        args = asc_testflight.build_parser().parse_args(argv)
        return asc_testflight.run_distribution(args, sleep_fn=lambda _: None)

    def test_waits_for_processing_attaches_groups_and_submits_review(self):
        self.state.processing_sequence = ["MISSING", "PROCESSING", "VALID"]
        with tempfile.NamedTemporaryFile("w", suffix=".md", encoding="utf-8") as notes:
            notes.write("# 0.8.6 发行说明\n\n## 主要变化\n\n- 优化多跳选路与隧道稳定性。\n")
            notes.flush()
            result = self.invoke([
                "--bundle-id", "com.peakpassvpn.ppvpn",
                "--version", "0.8.6",
                "--build", "570",
                "--groups", "Closed Beta, grp-ext-2, Closed Beta",
                "--notes-file", notes.name,
            ])
        self.assertEqual(result["build_id"], "bld-570")
        self.assertEqual(result["build_number"], "570")
        self.assertTrue(result["submitted"])
        self.assertEqual(result["state"], "WAITING_FOR_BETA_REVIEW")
        self.assertEqual(self.state.attached_groups["bld-570"], ["grp-ext-1", "grp-ext-2"])
        self.assertEqual(self.state.review_submissions, ["bld-570"])
        locs = self.state.localizations["bld-570"]
        self.assertEqual(len(locs), 1)
        self.assertEqual(locs[0]["locale"], "zh-Hans")
        self.assertIn("优化多跳选路", locs[0]["whatsNew"])
        self.assertNotIn("# 0.8.6", locs[0]["whatsNew"])

    def test_selects_highest_numeric_build_and_updates_existing_primary_locale(self):
        self.state.localizations["bld-570"] = [{"id": "loc-en", "locale": "en-US", "whatsNew": "old"}]
        os.environ["ASC_EXTERNAL_GROUPS"] = "grp-ext-1"
        result = self.invoke([
            "--bundle-id", "com.peakpassvpn.ppvpn",
            "--version", "0.8.6",
        ])
        self.assertEqual(result["build_id"], "bld-570")
        self.assertEqual(self.state.localizations["bld-570"][0]["whatsNew"],
                         "PPVPN 0.8.6 maintenance and reliability updates.")
        patches = [r for r in self.state.requests if r[0] == "PATCH"]
        self.assertEqual(len(patches), 1)

    def test_idempotent_when_already_approved_or_concurrent_409(self):
        for b in self.state.builds:
            if b["id"] == "bld-570":
                b["externalBuildState"] = "IN_BETA_TESTING"
        result = self.invoke([
            "--bundle-id", "com.peakpassvpn.ppvpn",
            "--version", "0.8.6",
            "--build", "570",
            "--groups", "grp-ext-1",
        ])
        self.assertFalse(result["submitted"])
        self.assertEqual(result["state"], "IN_BETA_TESTING")
        self.assertEqual(self.state.review_submissions, [])

        # Concurrent 409 transition to IN_BETA_REVIEW is treated as idempotent success.
        for b in self.state.builds:
            if b["id"] == "bld-570":
                b["externalBuildState"] = "READY_FOR_BETA_SUBMISSION"
        self.state.conflict_on_review = True
        result2 = self.invoke([
            "--bundle-id", "com.peakpassvpn.ppvpn",
            "--version", "0.8.6",
            "--build", "570",
            "--groups", "grp-ext-1",
        ])
        self.assertFalse(result2["submitted"])
        self.assertEqual(result2["state"], "IN_BETA_REVIEW")

    def test_idempotent_when_another_same_train_build_is_in_review_422(self):
        self.state.unprocessable_review_code = "ENTITY_UNPROCESSABLE.ANOTHER_BUILD_IN_REVIEW"
        result = self.invoke([
            "--bundle-id", "com.peakpassvpn.ppvpn",
            "--version", "0.8.6",
            "--build", "570",
            "--groups", "Closed Beta, grp-ext-2",
        ])
        self.assertEqual(result["build_id"], "bld-570")
        self.assertFalse(result["submitted"])
        self.assertEqual(result["state"], "READY_FOR_BETA_SUBMISSION")
        self.assertEqual(self.state.attached_groups["bld-570"], ["grp-ext-1", "grp-ext-2"])
        self.assertEqual(self.state.review_submissions, [])

        # Prefix sub-codes under ENTITY_UNPROCESSABLE.ANOTHER_BUILD_IN_REVIEW also succeed idempotently.
        self.state.unprocessable_review_code = "ENTITY_UNPROCESSABLE.ANOTHER_BUILD_IN_REVIEW.SAME_TRAIN"
        result2 = self.invoke([
            "--bundle-id", "com.peakpassvpn.ppvpn",
            "--version", "0.8.6",
            "--build", "570",
            "--groups", "grp-ext-1",
        ])
        self.assertFalse(result2["submitted"])

        # Unrelated 422 errors still fail the distribution run.
        self.state.unprocessable_review_code = "ENTITY_UNPROCESSABLE.INVALID_METADATA"
        with self.assertRaises(SystemExit) as err:
            self.invoke([
                "--bundle-id", "com.peakpassvpn.ppvpn",
                "--version", "0.8.6",
                "--build", "570",
                "--groups", "grp-ext-1",
            ])
        self.assertIn("422", str(err.exception))

    def test_rejects_internal_group_missing_compliance_and_failed_builds(self):
        with self.assertRaises(SystemExit) as internal_err:
            self.invoke([
                "--bundle-id", "com.peakpassvpn.ppvpn",
                "--version", "0.8.6",
                "--groups", "App Store Connect Users",
            ])
        self.assertIn("internal group", str(internal_err.exception))

        for b in self.state.builds:
            if b["id"] == "bld-570":
                b["externalBuildState"] = "MISSING_EXPORT_COMPLIANCE"
        with self.assertRaises(SystemExit) as comp_err:
            self.invoke([
                "--bundle-id", "com.peakpassvpn.ppvpn",
                "--version", "0.8.6",
                "--build", "570",
                "--groups", "grp-ext-1",
            ])
        self.assertIn("MISSING_EXPORT_COMPLIANCE", str(comp_err.exception))

        self.state.processing_sequence = ["INVALID"]
        with self.assertRaises(SystemExit) as proc_err:
            self.invoke([
                "--bundle-id", "com.peakpassvpn.ppvpn",
                "--version", "0.8.6",
                "--build", "570",
                "--groups", "grp-ext-1",
            ])
        self.assertIn("INVALID", str(proc_err.exception))


if __name__ == "__main__":
    unittest.main()
