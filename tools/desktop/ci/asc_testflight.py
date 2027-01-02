#!/usr/bin/env python3
"""Attaches an uploaded iOS build to external TestFlight beta groups and submits Beta App Review.

release.yml's ios and ios-testflight jobs (#1081), with the release
environment's App Store Connect team key, after approval:

    asc_testflight.py --bundle-id com.peakpassvpn.ppvpn --version 0.8.6 [--build 570]
                      [--groups <group-id-or-name,...>] [--notes-file docs/releases/0.8.6.md]
                      [--locale zh-Hans] [--timeout 1800] [--interval 20]

The key comes from the environment: ASC_KEY_ID, ASC_ISSUER_ID and ASC_KEY_P8.
Target external beta groups come from --groups or ASC_EXTERNAL_GROUPS
(comma-separated resource IDs or exact beta group names). Only external groups
belonging to the resolved app are accepted. Only the Python standard library
and openssl (via asc_profiles.token) are used.
"""

import argparse
import json
import os
import pathlib
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import asc_profiles  # noqa: E402

API = os.environ.get("ASC_API_BASE", "https://api.appstoreconnect.apple.com")
MAX_WHATS_NEW = 4000
REVIEW_DONE_OR_PENDING = frozenset({
    "WAITING_FOR_BETA_REVIEW",
    "IN_BETA_REVIEW",
    "BETA_APPROVED",
    "READY_FOR_BETA_TESTING",
    "IN_BETA_TESTING",
})


class AscHttpError(Exception):
    def __init__(self, method, path, status, detail):
        super().__init__(f"{method} {path}: HTTP {status}: {detail}")
        self.method = method
        self.path = path
        self.status = status
        self.detail = detail


def token_factory():
    key_id = os.environ["ASC_KEY_ID"]
    issuer = os.environ["ASC_ISSUER_ID"]
    p8 = os.environ["ASC_KEY_P8"]
    cached = {"jwt": None, "at": 0.0}

    def get():
        now = time.time()
        if cached["jwt"] is None or now - cached["at"] >= 480:
            cached["jwt"] = asc_profiles.token(key_id, issuer, p8, now=int(now))
            cached["at"] = now
        return cached["jwt"]

    return get


def request_json(get_token, method, url_or_path, body=None, query=None):
    if url_or_path.startswith("https://") or url_or_path.startswith("http://"):
        url = url_or_path
    else:
        url = f"{API}{url_or_path}"
        if query:
            url = f"{url}?{urllib.parse.urlencode(query)}"
    headers = {"Authorization": f"Bearer {get_token()}", "Accept": "application/json"}
    data = None
    if body is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(body).encode("utf-8")
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            raw = resp.read()
            return json.loads(raw) if raw else {}
    except urllib.error.HTTPError as err:
        path = urllib.parse.urlsplit(url).path
        try:
            detail = err.read().decode("utf-8", errors="replace")[:2000]
        finally:
            err.close()
        raise AscHttpError(method, path, err.code, detail) from None


def paginate(get_token, path, query=None):
    url = f"{API}{path}"
    if query:
        url = f"{url}?{urllib.parse.urlencode(query)}"
    expected_origin = urllib.parse.urlsplit(API)[:2]
    while True:
        page = request_json(get_token, "GET", url)
        yield page
        next_link = page.get("links", {}).get("next")
        if not next_link:
            return
        url = urllib.parse.urljoin(url, next_link)
        if urllib.parse.urlsplit(url)[:2] != expected_origin:
            raise SystemExit("unexpected origin for App Store Connect pagination")


def resolve_app_id(get_token, bundle_id):
    matches = []
    for page in paginate(get_token, "/v1/apps", {"filter[bundleId]": bundle_id, "limit": "50"}):
        for item in page.get("data", []):
            if item.get("attributes", {}).get("bundleId") == bundle_id:
                matches.append(item["id"])
    if len(matches) != 1:
        raise SystemExit(f"expected 1 App Store Connect app for bundleId {bundle_id!r}, found {len(matches)}")
    return matches[0]


def parse_groups_spec(spec):
    tokens = [part.strip() for part in (spec or "").split(",") if part.strip()]
    seen = set()
    ordered = []
    for item in tokens:
        if item not in seen:
            seen.add(item)
            ordered.append(item)
    return ordered


def resolve_external_groups(get_token, app_id, requested):
    if not requested:
        raise SystemExit("no external beta groups specified (pass --groups or set ASC_EXTERNAL_GROUPS)")
    groups = []
    for page in paginate(get_token, "/v1/betaGroups", {"filter[app]": app_id, "limit": "200"}):
        groups.extend(page.get("data", []))
    by_id = {g["id"]: g for g in groups}
    resolved = []
    seen_ids = set()
    for token in requested:
        if token in by_id:
            group = by_id[token]
        else:
            exact = [g for g in groups if g.get("attributes", {}).get("name") == token]
            if not exact:
                raise SystemExit(f"beta group {token!r} not found under app {app_id}")
            if len(exact) > 1:
                raise SystemExit(f"beta group name {token!r} is ambiguous ({len(exact)} matches); pass group ID")
            group = exact[0]
        attrs = group.get("attributes", {})
        if attrs.get("isInternalGroup"):
            raise SystemExit(f"beta group {attrs.get('name', group['id'])!r} ({group['id']}) is an internal group; "
                             "only external TestFlight groups may be configured")
        if group["id"] not in seen_ids:
            seen_ids.add(group["id"])
            resolved.append((group["id"], attrs.get("name") or group["id"]))
    return resolved


def list_matching_builds(get_token, app_id, marketing_version, build_number):
    prerelease_ids = []
    for page in paginate(get_token, "/v1/preReleaseVersions", {
        "filter[app]": app_id,
        "filter[platform]": "IOS",
        "filter[version]": marketing_version,
        "limit": "50",
    }):
        for item in page.get("data", []):
            attrs = item.get("attributes", {})
            if attrs.get("version") == marketing_version and attrs.get("platform") == "IOS":
                prerelease_ids.append(item["id"])
    if not prerelease_ids:
        return []

    candidates = []
    details_by_id = {}
    query = {
        "filter[app]": app_id,
        "filter[preReleaseVersion]": ",".join(prerelease_ids),
        "include": "buildBetaDetail",
        "limit": "200",
    }
    if build_number is not None:
        query["filter[version]"] = str(build_number)
    for page in paginate(get_token, "/v1/builds", query):
        for inc in page.get("included", []):
            if inc.get("type") == "buildBetaDetails":
                details_by_id[inc["id"]] = inc.get("attributes", {})
        for b in page.get("data", []):
            attrs = b.get("attributes", {})
            if build_number is not None and str(attrs.get("version")) != str(build_number):
                continue
            detail_rel = (b.get("relationships", {}).get("buildBetaDetail", {}).get("data") or {})
            detail_attrs = details_by_id.get(detail_rel.get("id"), {})
            candidates.append((b, detail_attrs))
    return candidates


def build_sort_key(entry):
    version_text = str(entry[0].get("attributes", {}).get("version", ""))
    if version_text.isdigit():
        return (1, int(version_text), version_text)
    return (0, 0, version_text)


def wait_for_valid_build(get_token, app_id, marketing_version, build_number, timeout, interval, sleep_fn=time.sleep):
    deadline = time.monotonic() + timeout
    while True:
        candidates = list_matching_builds(get_token, app_id, marketing_version, build_number)
        non_expired = [c for c in candidates if not c[0].get("attributes", {}).get("expired", False)]
        if non_expired:
            non_expired.sort(key=build_sort_key, reverse=True)
            build, detail = non_expired[0]
            attrs = build.get("attributes", {})
            state = attrs.get("processingState")
            bver = attrs.get("version", "?")
            if state == "VALID":
                return build, detail
            if state in ("FAILED", "INVALID"):
                raise SystemExit(f"iOS build {marketing_version} ({bver}) failed App Store Connect processing: {state}")
            status_msg = f"build {marketing_version} ({bver}) processingState={state}"
        elif candidates:
            raise SystemExit(f"iOS build {marketing_version} ({build_number or 'latest'}) is expired in App Store Connect")
        else:
            target = f"{marketing_version} ({build_number})" if build_number is not None else marketing_version
            status_msg = f"build {target} not yet indexed in App Store Connect"

        if time.monotonic() >= deadline:
            raise SystemExit(f"timed out after {timeout}s waiting for iOS {status_msg}")
        print(f"waiting for App Store Connect ({status_msg})...", flush=True)
        sleep_fn(interval)


def load_whats_new(version, notes_file=None):
    default_text = f"PPVPN {version} maintenance and reliability updates."
    path = pathlib.Path(notes_file) if notes_file else None
    if path is None or not path.is_file():
        return default_text
    raw = path.read_text(encoding="utf-8").strip()
    if not raw:
        return default_text
    cleaned = []
    for line in raw.splitlines():
        stripped = line.strip()
        if stripped.startswith("# "):
            continue
        if stripped.startswith("## "):
            cleaned.append(stripped[3:].strip())
        else:
            cleaned.append(line.rstrip())
    text = "\n".join(cleaned).strip() or default_text
    if len(text) > MAX_WHATS_NEW:
        text = text[: MAX_WHATS_NEW - 1].rstrip() + "…"
    return text


def upsert_whats_new(get_token, build_id, locale, whats_new):
    existing = []
    for page in paginate(get_token, f"/v1/builds/{urllib.parse.quote(build_id)}/betaBuildLocalizations",
                         {"limit": "50"}):
        existing.extend(page.get("data", []))
    target = next((item for item in existing if item.get("attributes", {}).get("locale") == locale), None)
    if target is None and existing:
        # Update the build's primary configured TestFlight locale so Apple Beta
        # Review always sees populated test notes even if the app's primary
        # locale differs from --locale.
        target = existing[0]
    if target is not None:
        loc_id = target["id"]
        loc_name = target.get("attributes", {}).get("locale", locale)
        request_json(get_token, "PATCH", f"/v1/betaBuildLocalizations/{urllib.parse.quote(loc_id)}", body={
            "data": {
                "type": "betaBuildLocalizations",
                "id": loc_id,
                "attributes": {"whatsNew": whats_new},
            },
        })
        return loc_name, "updated"
    request_json(get_token, "POST", "/v1/betaBuildLocalizations", body={
        "data": {
            "type": "betaBuildLocalizations",
            "attributes": {"locale": locale, "whatsNew": whats_new},
            "relationships": {"build": {"data": {"type": "builds", "id": build_id}}},
        },
    })
    return locale, "created"


def fetch_external_build_state(get_token, build_id):
    doc = request_json(get_token, "GET", f"/v1/builds/{urllib.parse.quote(build_id)}/buildBetaDetail")
    return doc.get("data", {}).get("attributes", {}).get("externalBuildState")


def attach_external_groups(get_token, build_id, groups):
    request_json(
        get_token,
        "POST",
        f"/v1/builds/{urllib.parse.quote(build_id)}/relationships/betaGroups",
        body={"data": [{"type": "betaGroups", "id": gid} for gid, _ in groups]},
    )


def is_another_build_in_review_error(err):
    if err.status != 422:
        return False
    detail = err.detail or ""
    try:
        doc = json.loads(detail)
    except (ValueError, TypeError):
        doc = None
    if isinstance(doc, dict):
        for item in doc.get("errors") or []:
            if isinstance(item, dict):
                code = str(item.get("code") or "")
                if code.startswith("ENTITY_UNPROCESSABLE.ANOTHER_BUILD_IN_REVIEW"):
                    return True
    return "ENTITY_UNPROCESSABLE.ANOTHER_BUILD_IN_REVIEW" in detail


def ensure_beta_review(get_token, build_id, initial_state=None):
    state = initial_state or fetch_external_build_state(get_token, build_id)
    if state == "MISSING_EXPORT_COMPLIANCE":
        raise SystemExit(f"build {build_id} is MISSING_EXPORT_COMPLIANCE; check ITSAppUsesNonExemptEncryption")
    if state == "BETA_REJECTED":
        raise SystemExit(f"build {build_id} externalBuildState is BETA_REJECTED")
    if state in REVIEW_DONE_OR_PENDING:
        return state, False
    if state != "READY_FOR_BETA_SUBMISSION":
        raise SystemExit(f"unexpected externalBuildState {state!r} for build {build_id}")
    try:
        request_json(get_token, "POST", "/v1/betaAppReviewSubmissions", body={
            "data": {
                "type": "betaAppReviewSubmissions",
                "relationships": {"build": {"data": {"type": "builds", "id": build_id}}},
            },
        })
    except AscHttpError as err:
        if err.status == 409:
            refreshed = fetch_external_build_state(get_token, build_id)
            if refreshed in REVIEW_DONE_OR_PENDING:
                return refreshed, False
        if is_another_build_in_review_error(err):
            refreshed = fetch_external_build_state(get_token, build_id) or state
            print(
                f"build {build_id}: another build in the same version train is already in Beta App Review "
                f"(HTTP 422 ENTITY_UNPROCESSABLE.ANOTHER_BUILD_IN_REVIEW); skipping duplicate review submission",
                flush=True,
            )
            return refreshed, False
        raise SystemExit(str(err)) from None
    return fetch_external_build_state(get_token, build_id) or "WAITING_FOR_BETA_REVIEW", True


def run_distribution(args, sleep_fn=time.sleep):
    groups_spec = args.groups if args.groups is not None else os.environ.get("ASC_EXTERNAL_GROUPS", "")
    requested_groups = parse_groups_spec(groups_spec)
    get_token = token_factory()
    try:
        app_id = resolve_app_id(get_token, args.bundle_id)
        groups = resolve_external_groups(get_token, app_id, requested_groups)
        build, detail = wait_for_valid_build(
            get_token, app_id, args.version, args.build, args.timeout, args.interval, sleep_fn=sleep_fn
        )
        build_id = build["id"]
        resolved_build = build.get("attributes", {}).get("version", "?")
        initial_state = detail.get("externalBuildState") or fetch_external_build_state(get_token, build_id)
        if initial_state == "MISSING_EXPORT_COMPLIANCE":
            raise SystemExit(
                f"iOS build {args.version} ({resolved_build}) is MISSING_EXPORT_COMPLIANCE; "
                "check ITSAppUsesNonExemptEncryption"
            )
        if initial_state == "BETA_REJECTED":
            raise SystemExit(f"iOS build {args.version} ({resolved_build}) was BETA_REJECTED")

        whats_new = load_whats_new(args.version, args.notes_file)
        used_locale, loc_action = upsert_whats_new(get_token, build_id, args.locale, whats_new)
        attach_external_groups(get_token, build_id, groups)
        # Re-read state after attaching external groups in case App Store Connect
        # transitions externalBuildState upon external group linkage.
        post_attach_state = fetch_external_build_state(get_token, build_id)
        final_state, submitted = ensure_beta_review(get_token, build_id, initial_state=post_attach_state)
    except AscHttpError as err:
        raise SystemExit(str(err)) from None

    group_summary = ", ".join(f"{name} ({gid})" for gid, name in groups)
    action = "submitted for Beta App Review" if submitted else "already in/past Beta App Review"
    print(
        f"iOS TestFlight {args.version} ({resolved_build}) [build {build_id}]: "
        f"notes {loc_action} ({used_locale}), attached to [{group_summary}], "
        f"{action} (state={final_state})"
    )
    return {
        "app_id": app_id,
        "build_id": build_id,
        "build_number": str(resolved_build),
        "groups": groups,
        "state": final_state,
        "submitted": submitted,
    }


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bundle-id", required=True, help="iOS app bundle identifier")
    parser.add_argument("--version", required=True, help="Marketing version (CFBundleShortVersionString)")
    parser.add_argument("--build", help="Exact build number (CFBundleVersion); omit to pick highest valid build")
    parser.add_argument("--groups", help="Comma-separated external betaGroup IDs or exact group names "
                                         "(defaults to ASC_EXTERNAL_GROUPS)")
    parser.add_argument("--notes-file", help="Optional Markdown release notes file for TestFlight What to Test")
    parser.add_argument("--locale", default="zh-Hans", help="Fallback locale when creating betaBuildLocalizations")
    parser.add_argument("--timeout", type=int, default=1800, help="Seconds to wait for build processingState=VALID")
    parser.add_argument("--interval", type=int, default=20, help="Polling interval in seconds")
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    run_distribution(args)


if __name__ == "__main__":
    main()
