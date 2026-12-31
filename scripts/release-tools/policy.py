"""Strict reader for a reviewed set of product and library declarations."""
import json
from pathlib import PurePosixPath
import re

NAME = re.compile(r"[a-z0-9][a-z0-9-]*")
SHA256 = re.compile(r"[0-9a-f]{64}")
REPO = re.compile(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+")
REQUIRED = {"repository", "siblings", "members", "workspace", "cargo_config",
            "reserved_prefixes", "related_repositories", "notices"}
OPTIONAL = {"direct", "transitive", "forks", "fork_owner", "harness", "production_features",
            "platform_edges", "resolved_features", "all_features"}


def require(valid, what):
    if not valid:
        raise ValueError(f"invalid release policy: {what}")


def unique(items):
    obj = dict(items)
    require(len(items) == len(obj), "duplicate key")
    return obj


def strings(items):
    return (isinstance(items, list) and all(isinstance(x, str) and x for x in items)
            and len(items) == len(set(items)))


def members(paths):
    return (isinstance(paths, dict) and paths and len(paths) == len(set(paths.values()))
            and all(NAME.fullmatch(k) and isinstance(v, str) and v
                    and not PurePosixPath(v).is_absolute() and ".." not in PurePosixPath(v).parts
                    and str(PurePosixPath(v)) == v and "\\" not in v for k, v in paths.items()))


def check_notices(n):
    flags = {"web", "direct_dependencies"}
    if isinstance(n, dict) and n.get("web"):
        flags.add("gitleaks_catalog")
    require(isinstance(n, dict) and set(n) == flags | {
        "license", "license_sha256", "markers", "attributions", "fork_licenses"},
        "notice fields")
    require(all(type(n[f]) is bool for f in flags)
            and n["license"] and isinstance(n["license"], str) and SHA256.fullmatch(n["license_sha256"])
            and strings(n["markers"]) and n["markers"] and isinstance(n["fork_licenses"], dict)
            and all(SHA256.fullmatch(d) for d in n["fork_licenses"].values())
            and isinstance(n["attributions"], list), "notice requirements")
    for item in n["attributions"]:
        require(set(item) == {"heading", "bytes", "sha256"} and isinstance(item["heading"], str)
                and item["heading"] and type(item["bytes"]) is int and item["bytes"] > 0
                and SHA256.fullmatch(item["sha256"]), "attribution")


def load(raw):
    """Retain declaration order, including Cargo workspace member order."""
    try:
        return validate(json.loads(raw, object_pairs_hook=unique))
    except (KeyError, AttributeError, TypeError) as exc:
        raise ValueError("invalid release policy field") from exc


def validate(graph):
    require(isinstance(graph, dict) and graph, "empty graph")
    owners = set()
    for name, rule in graph.items():
        require(NAME.fullmatch(name) and isinstance(rule, dict)
                and REQUIRED <= set(rule) <= REQUIRED | OPTIONAL, f"fields for {name}")
        require(REPO.fullmatch(rule["repository"]) and members(rule["members"])
                and type(rule["workspace"]) is bool
                and strings(rule["related_repositories"]) and strings(rule["reserved_prefixes"])
                and all(REPO.fullmatch(r) for r in rule["related_repositories"])
                and strings(rule["siblings"]) and strings(rule.get("transitive", []))
                and strings(rule.get("forks", [])), name)
        require(not owners.intersection(rule["members"]), "duplicate crate ownership")
        owners.update(rule["members"])
        config = rule["cargo_config"]
        if config is not None:
            require(set(config) == {"env"} and config["env"] and all(
                re.fullmatch("[A-Z][A-Z0-9_]*", key) and set(item) == {"value", "force"}
                and isinstance(item["value"], str) and item["force"] is True
                for key, item in config["env"].items()), "Cargo environment")
        check_notices(rule["notices"])
        if "harness" in rule:
            h = rule["harness"]
            require(not rule["siblings"] and set(h) == {"members", "exclude"}
                    and members(h["members"]) and strings(h["exclude"])
                    and set(h["exclude"]) <= rule["members"].keys(), "harness")
        for field in ("resolved_features", "all_features"):
            require(isinstance(rule.get(field, {}), dict)
                    and all(strings(v) for v in rule.get(field, {}).values()), field)
        for crate, edge in rule.get("platform_edges", {}).items():
            require(set(edge) == {"from", "target"} and crate in rule["members"]
                    and edge["from"] in rule["members"] and isinstance(edge["target"], str),
                    "platform edge")
        for crate, features in rule.get("production_features", {}).items():
            require(crate in rule["members"] and isinstance(features, str), "production features")
    for name, rule in graph.items():
        siblings = rule["siblings"]
        require(all(s in graph and not graph[s]["siblings"] for s in siblings), f"siblings for {name}")
        deps = {k for s in siblings for k in graph[s]["members"]}
        require(set(rule.get("transitive", [])) <= deps, f"transitive dependencies for {name}")
        edges = set()
        require(isinstance(rule.get("direct", []), list), "dependency declarations")
        for block in rule.get("direct", []):
            require({"from", "kind", "crates"} <= set(block) <= {"from", "kind", "crates", "target"}
                    and block["from"] in rule["members"]
                    and block["kind"] in ("dependencies", "dev-dependencies", "build-dependencies")
                    and strings(block["crates"]) and block["crates"]
                    and ("target" not in block or isinstance(block["target"], str) and block["target"]),
                    f"edges for {name}")
            for declaration in block["crates"]:
                crate, *features = declaration.split("/")
                key = (block["from"], block["kind"], block.get("target"), crate)
                require(crate in deps and strings(features) and key not in edges,
                        f"unknown or duplicate edge for {name}: {declaration}")
                edges.add(key)
        require(("fork_owner" in rule) == ("forks" in rule), "fork owner")
        if rule.get("fork_owner") != name:
            require(not rule["notices"]["fork_licenses"], "fork licenses without owned forks")
        if "fork_owner" in rule:
            owner = rule["fork_owner"]
            require(rule["forks"] and owner in (name, *siblings) and
                    set(rule["forks"]) == graph[owner]["notices"]["fork_licenses"].keys(),
                    f"forks for {name}")
    return graph
