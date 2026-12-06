#!/usr/bin/env python3
"""Validate JSON documents against the botocore bedrock-runtime service model.

usage: validate_bedrock_shapes.py SHAPES.json CASES.json
CASES.json: [{"name": str, "shape": "ConverseRequest"|"ConverseResponse"|..., "value": any}, ...]
Exit 1 and print every violation if any case fails. Request bodies are checked without the
`location: uri` members (modelId travels in the path, not the body).
"""
import base64
import binascii
import json
import re
import sys


def main():
    shapes = json.load(open(sys.argv[1]))["shapes"]
    cases = json.load(open(sys.argv[2]))
    bad = 0

    def check(v, shape_name, path, errs, body_root=False):
        s = shapes[shape_name]
        t = s["type"]
        if t == "structure":
            if s.get("document"):
                return
            if not isinstance(v, dict):
                errs.append(f"{path}: expected object for {shape_name}, got {type(v).__name__}")
                return
            members = s.get("members", {})
            if body_root:
                members = {k: m for k, m in members.items() if m.get("location") != "uri"}
            for k in v:
                if k not in members:
                    errs.append(f"{path}: unknown member '{k}' in {shape_name}")
            for r in s.get("required", []):
                if body_root and members.get(r) is None:
                    continue
                if r not in v:
                    errs.append(f"{path}: missing required '{r}' in {shape_name}")
            if s.get("union") and len([k for k in v if k in members]) != 1:
                errs.append(f"{path}: union {shape_name} needs exactly one member, got {sorted(v)}")
            for k, x in v.items():
                if k in members:
                    check(x, members[k]["shape"], f"{path}.{k}", errs)
        elif t == "list":
            if not isinstance(v, list):
                errs.append(f"{path}: expected array for {shape_name}")
                return
            if len(v) < s.get("min", 0) or len(v) > s.get("max", 1 << 62):
                errs.append(f"{path}: list length {len(v)} out of range in {shape_name}")
            for i, x in enumerate(v):
                check(x, s["member"]["shape"], f"{path}[{i}]", errs)
        elif t == "map":
            if not isinstance(v, dict):
                errs.append(f"{path}: expected map")
                return
            for k, x in v.items():
                check(k, s["key"]["shape"], f"{path}.<key {k}>", errs)
                check(x, s["value"]["shape"], f"{path}.{k}", errs)
        elif t == "string":
            if not isinstance(v, str):
                errs.append(f"{path}: expected string for {shape_name}, got {type(v).__name__}")
                return
            if "enum" in s and v not in s["enum"]:
                errs.append(f"{path}: '{v}' not in enum {s['enum']} ({shape_name})")
            if len(v) < s.get("min", 0) or len(v) > s.get("max", 1 << 62):
                errs.append(f"{path}: string length {len(v)} out of range in {shape_name}")
            if "pattern" in s and not re.fullmatch(s["pattern"], v):
                errs.append(f"{path}: '{v[:40]}' violates pattern {s['pattern']} ({shape_name})")
        elif t in ("integer", "long"):
            if isinstance(v, bool) or not isinstance(v, int):
                errs.append(f"{path}: expected integer for {shape_name}, got {v!r}")
                return
            if v < s.get("min", -(1 << 63)) or v > s.get("max", 1 << 63):
                errs.append(f"{path}: {v} out of range in {shape_name}")
        elif t in ("float", "double"):
            if isinstance(v, bool) or not isinstance(v, (int, float)):
                errs.append(f"{path}: expected number for {shape_name}")
                return
            if v < s.get("min", -1e300) or v > s.get("max", 1e300):
                errs.append(f"{path}: {v} out of range in {shape_name}")
        elif t == "boolean":
            if not isinstance(v, bool):
                errs.append(f"{path}: expected boolean")
        elif t == "blob":
            try:
                raw = base64.b64decode(v, validate=True)
            except (binascii.Error, TypeError, ValueError):
                errs.append(f"{path}: blob is not valid base64 ({shape_name})")
                return
            if len(raw) < s.get("min", 0):
                errs.append(f"{path}: blob shorter than min in {shape_name}")
        else:
            errs.append(f"{path}: unsupported shape type {t}")

    for c in cases:
        errs = []
        check(c["value"], c["shape"], c["name"], errs, body_root=c["shape"].endswith("Request"))
        for e in errs:
            print("FAIL", e)
        bad += len(errs)
    print(f"checked {len(cases)} cases, {bad} violations")
    sys.exit(1 if bad else 0)


main()
