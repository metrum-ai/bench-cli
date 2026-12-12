# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Check release requirements against the frozen selection and recorded milestone."""
import argparse
import json
import re
from pathlib import Path

import validate_results


LIVE_SURFACES = {"engine", "runtime", "runtime metric", "cache", "offload", "session", "real server"}
LIVE_LABELS = LIVE_SURFACES | {"kv cache", "inference engine", "measurement", "metrics", "telemetry"}
IMAGE = re.compile(r"[^\s@]+@sha256:[0-9a-f]{64}")


def read(path):
    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=validate_results.unique_object)


def text_field(obj, key):
    value = obj.get(key)
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"expected nonempty {key}")
    return value


def check(release, milestone, coverage, catalog, selected):
    if milestone.get("release") != release or coverage.get("release") != release:
        raise ValueError("release does not match milestone export and coverage manifest")
    issues = {}
    if not isinstance(milestone.get("issues"), list):
        raise ValueError("milestone export requires issues")
    for issue in milestone["issues"]:
        number = issue["number"]
        if type(number) is not int or number < 1 or number in issues:
            raise ValueError(f"invalid or duplicate milestone issue {number}")
        if issue["state"] not in {"open", "closed"} or not isinstance(issue["labels"], list):
            raise ValueError(f"invalid state or labels for issue {number}")
        labels = set()
        for label in issue["labels"]:
            if not isinstance(label, str) or not label.strip():
                raise ValueError(f"invalid label on issue {number}")
            labels.add(re.sub(r"[-_ ]+", " ", label.strip().casefold()))
        issues[number] = (issue["state"], labels)

    features = coverage.get("features")
    if not isinstance(features, dict):
        raise ValueError("coverage manifest requires features")
    missing = sorted(number for number in issues if str(number) not in features)
    if missing:
        raise ValueError("unmapped milestone issues: " + ", ".join(f"#{number}" for number in missing))

    open_issues = []
    for key, feature in features.items():
        if not re.fullmatch(r"[1-9][0-9]*", key) or int(key) not in issues:
            raise ValueError(f"coverage entry #{key} is absent from milestone")
        if not isinstance(feature, dict):
            raise ValueError(f"invalid coverage entry #{key}")
        state, labels = issues[int(key)]
        if "deferral" in feature or "exemption" in feature:
            disposition = "deferral" if state == "open" else "exemption"
            if set(feature) != {disposition} or not isinstance(feature[disposition], dict):
                raise ValueError(f"#{key}: a reviewed {disposition} is required for a {state} issue disposition")
            text_field(feature[disposition], "reviewer")
            text_field(feature[disposition], "reason")
            continue
        if state == "open":
            open_issues.append(key)
        surface = text_field(feature, "surface")
        if surface not in LIVE_SURFACES | {"client", "harness", "documentation"}:
            raise ValueError(f"unknown feature surface for #{key}")
        cases = feature.get("cases")
        if not isinstance(cases, dict) or not cases:
            raise ValueError(f"unmapped milestone feature #{key}")
        live = False
        for case, mapping in cases.items():
            if case not in catalog or catalog[case]["Tier"] not in validate_results.REQUIRED_TIERS:
                raise ValueError(f"#{key}: {case} is not a gating catalog case")
            if case not in selected:
                raise ValueError(f"#{key}: mapped case {case} is unselected")
            if not isinstance(mapping, dict):
                raise ValueError(f"#{key}: invalid mapping for {case}")
            text_field(mapping, "runtime")
            text_field(mapping, "criteria")
            image = mapping["image"]
            is_live = catalog[case]["Live server"] == "yes"
            if image is not None or is_live:
                if not isinstance(image, str) or not IMAGE.fullmatch(image):
                    raise ValueError(f"#{key}: {case} requires a digest-pinned image reference")
            live |= is_live
        if (surface in LIVE_SURFACES or labels & LIVE_LABELS) and not live:
            raise ValueError(f"#{key}: engine/runtime coverage requires a live server case")
    if open_issues:
        raise ValueError("open milestone issues require reviewed deferral: " + ", ".join(f"#{key}" for key in open_issues))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("milestone", "coverage", "catalog", "selection"):
        parser.add_argument("--" + arg, required=True, type=Path)
    parser.add_argument("--release", required=True)
    parser.add_argument("--candidate-sha", required=True)
    args = parser.parse_args()
    try:
        rows = validate_results.load_catalog(args.catalog)
        selection = validate_results.load_selection(args.selection, args.catalog, rows, args.candidate_sha)
        check(args.release, read(args.milestone), read(args.coverage), rows, selection["selected"])
    except (OSError, KeyError, ValueError, TypeError) as exc:
        parser.exit(1, f"feature coverage failed: {exc}\n")
    print(f"FEATURE-COVERAGE-OK {args.release} {args.candidate_sha}")


if __name__ == "__main__":
    main()
