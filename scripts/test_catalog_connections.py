#!/usr/bin/env python3
"""Cross-project connections, the `public-https` alias and `tracingExcludePaths`.

A CONNECTION joins a component of one project to a web component of another, in the same
environment, and exists only when both say so:

    the caller:   egress: {services: [{project: ledger, component: api, port: 8080}]}
    the callee:   allowFrom: [{project: shop, component: web}]

The generator renders the two NetworkPolicies of it (`peer-egress-<caller>` in the
caller's namespace, `peer-ingress-<callee>` in the callee's) or refuses the catalog.

What these tests would catch. The policies are judged the way the API server judges
them (`reaches` below: every policy selecting the pod, rules unioned, namespace and pod
selectors matched on labels, ipBlock on the address), not by their shape, so "the rule
exists" is never the assertion. The questions are: can exactly the named caller reach
exactly the named port, and can nobody else; and is every half-declared, misdirected or
cross-environment connection refused before anything is written.
"""
from __future__ import annotations

import copy
import ipaddress
import pathlib
import shutil
import sys
import unittest

import yaml

ROOT = pathlib.Path(__file__).resolve().parent.parent
HELM = shutil.which("helm")

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
_BYTECODE, sys.dont_write_bytecode = sys.dont_write_bytecode, True
from test_catalog_egress import Fixture  # noqa: E402
from test_service_chart import render  # noqa: E402
sys.dont_write_bytecode = _BYTECODE

EGRESS_LABEL = "orbit.local/egress"
POD_ADDRESS = "10.42.3.7"          # a pod's address on the cluster's pod network


def catalog() -> dict:
    """Two projects that call each other, and one that is no part of it.

    shop/web and shop/housekeeping call ledger/api on 8080; ledger/worker calls shop/web
    on 8000. shop/mailer is narrowed and connected to nothing; `bystander` is a third
    project. Every project runs in prod and dev."""
    envs = {"prod": {}, "dev": {"enabled": True}}
    return {"version": 3, "projects": [
        {"id": "shop", "name": "Shop", "hosted": "self", "environments": copy.deepcopy(envs), "components": [
            {"name": "web", "kind": "web", "image": "example/shop-web", "port": 8000, "path": "/",
             "egress": {"cidrs": ["dns", "public-https"],
                        "services": [{"project": "ledger", "component": "api", "port": 8080}]},
             "allowFrom": [{"project": "ledger", "component": "worker"}]},
            {"name": "housekeeping", "kind": "cron", "image": "example/shop-web", "schedule": "0 3 * * *",
             "egress": {"services": [{"project": "ledger", "component": "api", "port": 8080}]}},
            {"name": "mailer", "kind": "worker", "image": "example/shop-mailer", "egress": {"cidrs": ["dns"]}},
        ]},
        {"id": "ledger", "name": "Ledger", "hosted": "self", "environments": copy.deepcopy(envs), "components": [
            {"name": "api", "kind": "web", "image": "example/ledger-api", "port": 8080, "path": "/",
             "allowFrom": [{"project": "shop", "component": "web"}, {"project": "shop", "component": "housekeeping"}]},
            {"name": "worker", "kind": "worker", "image": "example/ledger-worker",
             "egress": {"cidrs": ["dns"], "services": [{"project": "shop", "component": "web", "port": 8000}]}},
            {"name": "admin", "kind": "web", "image": "example/ledger-admin", "port": 9000, "path": "/admin"},
        ]},
        {"id": "bystander", "name": "Bystander", "hosted": "self", "environments": copy.deepcopy(envs), "components": [
            {"name": "web", "kind": "web", "image": "example/bystander", "port": 8080, "path": "/"},
        ]},
    ]}


def component(cat: dict, project: str, name: str) -> dict:
    proj = next(p for p in cat["projects"] if p["id"] == project)
    return next(c for c in proj["components"] if c["name"] == name)


NARROWED = {("shop", "web"), ("shop", "housekeeping"), ("shop", "mailer"), ("ledger", "worker")}


class Cluster:
    """Every NetworkPolicy of a generated namespaces.yaml, asked the API server's way."""

    def __init__(self, docs: list, narrowed=frozenset(NARROWED)):
        self.policies = [d for d in docs if d.get("kind") == "NetworkPolicy"]
        self.namespaces = {d["metadata"]["name"]: d["metadata"].get("labels") or {} for d in docs if d.get("kind") == "Namespace"}
        self.narrowed = narrowed

    def pod(self, project: str, env: str, comp: str) -> dict:
        labels = {"app.kubernetes.io/name": comp, "app.kubernetes.io/instance": project}
        if (project, comp) in self.narrowed:
            labels[EGRESS_LABEL] = "declared"
        return {"ns": f"{project}-{env}", "labels": labels, "ip": POD_ADDRESS}

    @staticmethod
    def _matches(selector, labels: dict) -> bool:
        if selector is None:
            return False
        for k, v in (selector.get("matchLabels") or {}).items():
            if labels.get(k) != v:
                return False
        for e in selector.get("matchExpressions") or []:
            present, values = e["key"] in labels, e.get("values") or []
            if e["operator"] == "Exists" and not present: return False
            if e["operator"] == "DoesNotExist" and present: return False
            if e["operator"] == "In" and (not present or labels[e["key"]] not in values): return False
            if e["operator"] == "NotIn" and present and labels[e["key"]] in values: return False
        return True

    def _ns_labels(self, ns: str) -> dict:
        return {"kubernetes.io/metadata.name": ns, **self.namespaces.get(ns, {})}

    def _peer(self, peer: dict, own_ns: str, other: dict) -> bool:
        if "ipBlock" in peer:
            addr, block = ipaddress.ip_address(other["ip"]), peer["ipBlock"]
            return addr in ipaddress.ip_network(block["cidr"]) and not any(
                addr in ipaddress.ip_network(x) for x in block.get("except") or [])
        if other.get("ns") is None:
            return False                      # an address outside the cluster matches no selector
        if "namespaceSelector" in peer:
            if not self._matches(peer["namespaceSelector"], self._ns_labels(other["ns"])):
                return False
        elif other["ns"] != own_ns:
            return False                      # a bare podSelector is this namespace only
        return self._matches(peer.get("podSelector", {}), other["labels"]) if "podSelector" in peer else True

    @staticmethod
    def _port(rule: dict, port: int, protocol: str) -> bool:
        ports = rule.get("ports")
        return not ports or any(p.get("port") == port and p.get("protocol", "TCP") == protocol for p in ports)

    def _allowed(self, pod: dict, other: dict, port: int, protocol: str, direction: str) -> bool:
        kind = "Egress" if direction == "egress" else "Ingress"
        selecting = [p for p in self.policies if p["metadata"]["namespace"] == pod["ns"]
                     and kind in (p["spec"].get("policyTypes") or []) and self._matches(p["spec"].get("podSelector"), pod["labels"])]
        if not selecting:
            return True                       # no policy of that direction selects it: open
        side = "to" if direction == "egress" else "from"
        for p in selecting:
            for rule in p["spec"].get(direction) or []:
                peers = rule.get(side)
                if self._port(rule, port, protocol) and (not peers or any(self._peer(x, pod["ns"], other) for x in peers)):
                    return True
        return False

    def reaches(self, src: dict, dst: dict, port: int, protocol: str = "TCP") -> bool:
        """A connection opens when the source's egress AND the destination's ingress allow it."""
        out = self._allowed(src, dst, port, protocol, "egress")
        return out and (dst.get("ns") is None or self._allowed(dst, src, port, protocol, "ingress"))

    def named(self, namespace: str, name: str) -> dict:
        (found,) = [p for p in self.policies if p["metadata"]["namespace"] == namespace and p["metadata"]["name"] == name]
        return found


def outside(address: str) -> dict:
    return {"ns": None, "labels": {}, "ip": address}


class Generated(unittest.TestCase):
    def generate(self, cat: dict, instance_extra: dict | None = None) -> Fixture:
        fx = Fixture(yaml.safe_dump(cat, sort_keys=False), instance_extra)
        self.addCleanup(fx.close)
        return fx

    def good(self, cat: dict | None = None) -> tuple:
        fx = self.generate(cat or catalog())
        self.assertEqual(fx.proc.returncode, 0, fx.output())
        return fx, Cluster(fx.box.docs("namespaces.yaml"))

    def refused(self, cat: dict, *says: str, instance_extra=None) -> str:
        fx = self.generate(cat, instance_extra)
        self.assertNotEqual(fx.proc.returncode, 0, "the catalog was accepted")
        for part in says:
            self.assertIn(part, fx.output())
        self.assertEqual(sorted(p.name for p in (fx.box.root / "clusters" / "apps").glob("*.yaml")), [],
                         "a refused catalog wrote something")
        return fx.output()


class AConnectionIsExactlyWhatBothSidesNamed(Generated):
    def test_the_named_callers_reach_the_named_port_and_nobody_else_does(self):
        _, k = self.good()
        for env in ("prod", "dev"):
            for name, src, dst, port, want in (
                    ("shop/web calls ledger/api", ("shop", "web"), ("ledger", "api"), 8080, True),
                    ("shop/housekeeping calls ledger/api", ("shop", "housekeeping"), ("ledger", "api"), 8080, True),
                    ("ledger/worker calls shop/web", ("ledger", "worker"), ("shop", "web"), 8000, True),
                    # another port of the callee
                    ("the callee's other ports stay shut", ("shop", "web"), ("ledger", "api"), 9000, False),
                    ("...and its metrics-like ports", ("shop", "web"), ("ledger", "api"), 9090, False),
                    # another component of the callee's project, on that component's own port
                    ("a sibling of the callee is not part of it", ("shop", "web"), ("ledger", "admin"), 9000, False),
                    ("...nor on the connection's port", ("shop", "web"), ("ledger", "worker"), 8080, False),
                    # a narrowed component of the caller's project that declared nothing
                    ("a sibling of the caller is not admitted", ("shop", "mailer"), ("ledger", "api"), 8080, False),
                    # a component with the open grant: it may dial, the callee does not admit it
                    ("the callee's project calling back the other way", ("ledger", "api"), ("shop", "web"), 8000, False),
                    ("a third project is not admitted", ("bystander", "web"), ("ledger", "api"), 8080, False),
                    ("...nor by the other callee", ("bystander", "web"), ("shop", "web"), 8000, False),
                    ("the connection has one direction", ("ledger", "worker"), ("shop", "housekeeping"), 8000, False)):
                with self.subTest(name, env=env):
                    self.assertIs(k.reaches(k.pod(src[0], env, src[1]), k.pod(dst[0], env, dst[1]), port), want)

    def test_a_connection_never_crosses_environments(self):
        _, k = self.good()
        for src_env, dst_env in (("dev", "prod"), ("prod", "dev")):
            with self.subTest(src=src_env, dst=dst_env):
                self.assertFalse(k.reaches(k.pod("shop", src_env, "web"), k.pod("ledger", dst_env, "api"), 8080))
                self.assertFalse(k.reaches(k.pod("ledger", src_env, "worker"), k.pod("shop", dst_env, "web"), 8000))

    def test_a_pod_that_borrows_the_component_name_in_another_namespace_is_not_the_caller(self):
        """The peer is a namespace AND a pod in one element. As two elements it would read
        "anything in that namespace, or any pod with these labels here"."""
        _, k = self.good()
        impostor = {"ns": "bystander-prod", "ip": POD_ADDRESS,
                    "labels": {"app.kubernetes.io/name": "web", "app.kubernetes.io/instance": "shop"}}
        self.assertFalse(k.reaches(impostor, k.pod("ledger", "prod", "api"), 8080))
        stranger = {"ns": "shop-prod", "ip": POD_ADDRESS, "labels": {"app.kubernetes.io/name": "debug"}}
        self.assertFalse(k.reaches(stranger, k.pod("ledger", "prod", "api"), 8080),
                         "being in the caller's namespace is not being the caller")
        for policy in k.policies:
            if policy["metadata"]["name"].startswith("peer-"):
                rules = policy["spec"].get("egress") or policy["spec"].get("ingress")
                for rule in rules:
                    for peer in rule.get("to") or rule.get("from"):
                        self.assertEqual(sorted(peer), ["namespaceSelector", "podSelector"])
                        self.assertEqual(sorted(peer["podSelector"]["matchLabels"]),
                                         ["app.kubernetes.io/instance", "app.kubernetes.io/name"])
                    self.assertEqual(len(rule["ports"]), 1)
                    self.assertEqual(rule["ports"][0]["protocol"], "TCP")

    def test_every_way_out_has_its_way_in_and_the_reverse(self):
        _, k = self.good()
        out, into = set(), set()
        for p in k.policies:
            ns, name = p["metadata"]["namespace"], p["metadata"]["name"]
            if name.startswith("peer-egress-"):
                self.assertEqual(p["spec"]["policyTypes"], ["Egress"])
                for rule in p["spec"]["egress"]:
                    (peer,) = rule["to"]
                    out.add((ns, name[len("peer-egress-"):], peer["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"],
                             peer["podSelector"]["matchLabels"]["app.kubernetes.io/name"], rule["ports"][0]["port"]))
            if name.startswith("peer-ingress-"):
                self.assertEqual(p["spec"]["policyTypes"], ["Ingress"])
                (rule,) = p["spec"]["ingress"]
                for peer in rule["from"]:
                    into.add((peer["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"],
                              peer["podSelector"]["matchLabels"]["app.kubernetes.io/name"], ns, name[len("peer-ingress-"):], rule["ports"][0]["port"]))
        self.assertEqual(out, into)
        self.assertEqual(out, {(f"shop-{e}", c, f"ledger-{e}", "api", 8080) for e in ("prod", "dev") for c in ("web", "housekeeping")}
                         | {(f"ledger-{e}", "worker", f"shop-{e}", "web", 8000) for e in ("prod", "dev")})

    def test_what_a_connection_adds_takes_nothing_else_away_or_open(self):
        """The policies of a connection ADD one way out and one way in. The callee keeps
        the door Traefik and Prometheus use, the caller keeps its resolver and siblings,
        and a project that is no part of any connection renders byte for byte as before."""
        with_links, k = self.good()
        plain = catalog()
        for p in plain["projects"]:
            for c in p["components"]:
                c.pop("allowFrom", None)
                if "egress" in c:
                    c["egress"].pop("services", None)
                    c["egress"].setdefault("cidrs", ["dns"])
        without, k0 = self.good(plain)
        mine = lambda fx, ns: [d for d in fx.box.docs("namespaces.yaml") if (d.get("metadata") or {}).get("namespace") == ns
                               and not d["metadata"]["name"].startswith("peer-")]
        for env in ("prod", "dev"):
            self.assertEqual(mine(with_links, f"bystander-{env}"), mine(without, f"bystander-{env}"))
            self.assertEqual(mine(with_links, f"ledger-{env}"), mine(without, f"ledger-{env}"),
                             "beside its peer policies the callee's namespace is unchanged")
            traefik = {"ns": "traefik", "labels": {"app.kubernetes.io/name": "traefik"}, "ip": POD_ADDRESS}
            self.assertTrue(k.reaches(traefik, k.pod("ledger", env, "api"), 8080))
            self.assertTrue(k.reaches(k.pod("shop", env, "web"), k.pod("shop", env, "mailer"), 9999), "siblings")
            self.assertTrue(k.reaches(k.pod("shop", env, "housekeeping"),
                                      {"ns": "kube-system", "labels": {"k8s-app": "kube-dns"}, "ip": "10.43.0.10"}, 53, "UDP"))
        self.assertEqual([p["metadata"]["name"] for p in k0.policies if p["metadata"]["name"].startswith("peer-")], [])

    def test_the_admitting_half_is_the_generators_and_never_reaches_the_chart(self):
        fx, _ = self.good()
        for app in sorted((fx.box.root / "clusters" / "apps").glob("*-*.yaml")):
            text = app.read_text()
            self.assertNotIn("allowFrom", text, app.name)
        (shop,) = [d for d in fx.box.docs("shop-prod.yaml") if d.get("kind") == "Application"]
        web = next(c for c in shop["spec"]["source"]["helm"]["valuesObject"]["components"] if c["name"] == "web")
        self.assertEqual(web["egress"]["services"], [{"project": "ledger", "component": "api", "port": 8080}],
                         "the calling half rides to the chart, which stamps the narrowed label for any egress")

    @unittest.skipUnless(HELM, "helm is not installed here")
    def test_the_chart_accepts_the_values_and_labels_a_caller_that_names_only_services(self):
        fx, _ = self.good()
        (shop,) = [d for d in fx.box.docs("shop-prod.yaml") if d.get("kind") == "Application"]
        proc = render(yaml.safe_dump(shop["spec"]["source"]["helm"]["valuesObject"]))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        cron = next(d for d in yaml.safe_load_all(proc.stdout) if d and d["kind"] == "CronJob" and d["metadata"]["name"].endswith("housekeeping"))
        self.assertEqual(cron["spec"]["jobTemplate"]["spec"]["template"]["metadata"]["labels"][EGRESS_LABEL], "declared",
                         "without the label the peer-egress policy selects nothing and the open grant still does")

    def test_a_caller_that_names_only_services_reaches_no_address_at_all(self):
        _, k = self.good()
        policy = k.named("shop-prod", "egress-housekeeping")
        self.assertNotIn("ipBlock", yaml.safe_dump(policy))
        pod = k.pod("shop", "prod", "housekeeping")
        self.assertFalse(k.reaches(pod, outside("93.184.216.34"), 443))
        self.assertFalse(k.reaches(pod, outside("169.254.169.254"), 80))


class OneEnvironmentWithoutTheCaller(Generated):
    def test_where_the_caller_does_not_run_nothing_is_admitted(self):
        """The caller lives in dev only. In prod the callee's `allowFrom` names a
        component that is not there: no policy is rendered for it, and nothing is open."""
        cat = catalog()
        component(cat, "shop", "housekeeping")["environments"] = ["dev"]
        _, k = self.good(cat)
        prod_from = [p["podSelector"]["matchLabels"]["app.kubernetes.io/name"]
                     for p in k.named("ledger-prod", "peer-ingress-api")["spec"]["ingress"][0]["from"]]
        self.assertEqual(prod_from, ["web"])
        dev_from = [p["podSelector"]["matchLabels"]["app.kubernetes.io/name"]
                    for p in k.named("ledger-dev", "peer-ingress-api")["spec"]["ingress"][0]["from"]]
        self.assertEqual(dev_from, ["housekeeping", "web"])
        self.assertFalse(k.reaches(k.pod("shop", "prod", "housekeeping"), k.pod("ledger", "prod", "api"), 8080))
        self.assertTrue(k.reaches(k.pod("shop", "dev", "housekeeping"), k.pod("ledger", "dev", "api"), 8080))


class WhatIsRefused(Generated):
    def test_half_a_connection_is_refused_from_either_side(self):
        cat = catalog()
        component(cat, "ledger", "api")["allowFrom"] = [{"project": "shop", "component": "web"}]
        self.refused(cat, "component 'housekeeping' connects to 'ledger'/'api'", "does not admit it",
                     "allowFrom: [{project: shop, component: housekeeping}]")
        cat = catalog()
        component(cat, "ledger", "api").pop("allowFrom")
        self.refused(cat, "connects to 'ledger'/'api'", "does not admit it")
        cat = catalog()
        component(cat, "shop", "housekeeping")["egress"] = {"cidrs": ["dns"]}
        self.refused(cat, "component 'api' admits 'shop'/'housekeeping'", "declares no connection to it",
                     "egress: {services: [{project: ledger, component: api, port: 8080}]}")
        cat = catalog()
        component(cat, "shop", "housekeeping").pop("egress")
        self.refused(cat, "admits 'shop'/'housekeeping'", "declares no connection to it")

    def test_a_target_that_is_not_there_or_does_not_listen_there(self):
        for name, change, says in (
                ("no such project", lambda c: component(c, "shop", "housekeeping")["egress"]["services"][0].update(project="ghost"),
                 ("names project 'ghost'", "the catalog has no such project")),
                ("no such component", lambda c: component(c, "shop", "housekeeping")["egress"]["services"][0].update(component="ghost"),
                 ("names 'ledger'/'ghost'", "has no component 'ghost'")),
                ("another port", lambda c: [x["egress"]["services"][0].update(port=8081) for x in (component(c, "shop", "web"), component(c, "shop", "housekeeping"))],
                 ("on port 8081", "listens on 8080")),
                ("the callee is a worker", lambda c: (component(c, "shop", "web")["egress"]["services"][0].update(component="worker"),),
                 ("'ledger'/'worker'", "is not a `kind: web` component with a `port`")),
                ("allowFrom on a worker", lambda c: component(c, "ledger", "worker").update(allowFrom=[{"project": "shop", "component": "web"}]),
                 ("component 'worker' declares allowFrom", "not a `kind: web` component with a `port`")),
                ("allowFrom names no such project", lambda c: component(c, "ledger", "api")["allowFrom"].append({"project": "ghost", "component": "web"}),
                 ("allowFrom names project 'ghost'", "the catalog has no such project")),
                ("allowFrom names no such component", lambda c: component(c, "ledger", "api")["allowFrom"].append({"project": "shop", "component": "ghost"}),
                 ("allowFrom names 'shop'/'ghost'", "has no component 'ghost'")),
                ("the callee is hosted elsewhere", lambda c: (c["projects"].append({"id": "partner", "name": "Partner", "hosted": "external",
                                                                                  "environments": {"prod": {"hostnames": ["partner.example.org"]}}}),
                                                             component(c, "shop", "mailer")["egress"].update(services=[{"project": "partner", "component": "api", "port": 443}])),
                 ("names project 'partner'", "does not run on this platform"))):
            with self.subTest(name):
                cat = catalog()
                change(cat)
                self.refused(cat, *says)

    def test_a_connection_stays_inside_one_environment(self):
        cat = catalog()
        next(p for p in cat["projects"] if p["id"] == "ledger")["environments"].pop("dev")
        self.refused(cat, "'shop'/'dev' component", "project 'ledger' has no environment 'dev'",
                     "a connection stays inside one environment")
        cat = catalog()
        component(cat, "ledger", "api")["environments"] = ["prod"]
        self.refused(cat, "'shop'/'dev' component", "connects to 'ledger'/'api', which does not exist in environment 'dev'")
        for key in ("env", "environment", "namespace"):
            with self.subTest(key=key):
                cat = catalog()
                component(cat, "shop", "web")["egress"]["services"][0][key] = "prod"
                self.refused(cat, f"egress.services entry has the unknown key '{key}'", "a connection stays inside one environment")
                cat = catalog()
                component(cat, "ledger", "api")["allowFrom"][0][key] = "prod"
                self.refused(cat, f"allowFrom entry has the unknown key '{key}'", "a connection stays inside one environment")

    def test_the_platform_the_agent_plane_and_the_project_itself_are_no_targets(self):
        for target, says in (("orbit-agents", "which is not a tenant project"), ("platform", "which is not a tenant project"),
                             ("kube-system", "the catalog has no such project"), ("monitoring", "the catalog has no such project"),
                             ("traefik", "the catalog has no such project"), ("orbit", "the catalog has no such project"),
                             ("argocd", "the catalog has no such project"), ("cnpg-system", "the catalog has no such project")):
            with self.subTest(calls=target):
                cat = catalog()
                component(cat, "shop", "mailer")["egress"]["services"] = [{"project": target, "component": "web", "port": 8080}]
                self.refused(cat, "component 'mailer'", "egress.services", says)
            with self.subTest(admits=target):
                cat = catalog()
                component(cat, "ledger", "admin")["allowFrom"] = [{"project": target, "component": "web"}]
                self.refused(cat, "component 'admin'", "allowFrom", says)
        cat = catalog()
        component(cat, "shop", "mailer")["egress"]["services"] = [{"project": "shop", "component": "web", "port": 8000}]
        self.refused(cat, "component 'mailer'", "egress.services names its own project 'shop'", "share a namespace")
        cat = catalog()
        component(cat, "ledger", "admin")["allowFrom"] = [{"project": "ledger", "component": "worker"}]
        self.refused(cat, "component 'admin'", "allowFrom names its own project 'ledger'")

    def test_an_entry_of_another_shape_is_refused_by_field(self):
        good = {"project": "ledger", "component": "api", "port": 8080}
        for name, services, says in (
                ("not a list", good, "declares egress.services as"),
                ("an empty list", [], "declares egress.services as"),
                ("a string entry", ["ledger/api:8080"], "every egress.services entry is a mapping"),
                ("no port", [{"project": "ledger", "component": "api"}], "names no `port`"),
                ("no component", [{"project": "ledger", "port": 8080}], "names no `component`"),
                ("a quoted port", [dict(good, port="8080")], "is not a port number"),
                ("port 0", [dict(good, port=0)], "is not a port number"),
                ("port 65536", [dict(good, port=65536)], "is not a port number"),
                ("a boolean port", [dict(good, port=True)], "is not a port number"),
                ("a project that is no id", [dict(good, project="Ledger_Prod")], "is not a project id"),
                ("a project with a selector in it", [dict(good, project="ledger,x=y")], "is not a project id"),
                ("a component that is no name", [dict(good, component="api/../x")], "is not a component name"),
                ("an unknown key", [dict(good, protocol="UDP")], "has the unknown key 'protocol'"),
                ("the same target twice", [good, dict(good)], "names 'ledger'/'api' twice")):
            with self.subTest(name):
                cat = catalog()
                component(cat, "shop", "web")["egress"]["services"] = services
                self.refused(cat, "component 'web'", says)
        ok = {"project": "shop", "component": "web"}
        for name, allow, says in (
                ("not a list", ok, "declares allowFrom as"),
                ("an empty list", [], "declares allowFrom as"),
                ("a string entry", ["shop/web"], "every allowFrom entry is a mapping"),
                ("a port on the admitting side", [dict(ok, port=8080)], "has the unknown key 'port'"),
                ("a wildcard", [{"project": "*", "component": "*"}], "is not a project id"),
                ("no component", [{"project": "shop"}], "names no `component`"),
                ("the same caller twice", [ok, dict(ok)], "names 'shop'/'web' twice")):
            with self.subTest("allowFrom: " + name):
                cat = catalog()
                component(cat, "ledger", "api")["allowFrom"] = allow
                self.refused(cat, "component 'api'", says)

    def test_egress_with_nothing_in_it_is_still_refused(self):
        service = {"project": "ledger", "component": "api", "port": 8080}
        for egress in ({}, {"cidrs": []}, {"cidrs": [], "services": [service]}):
            with self.subTest(egress=egress):
                cat = catalog()
                component(cat, "shop", "housekeeping")["egress"] = egress
                if "services" not in egress:
                    component(cat, "ledger", "api")["allowFrom"] = [{"project": "shop", "component": "web"}]
                self.refused(cat, "egress.cidrs", "it must be a non-empty list of alias names")


class PublicHttps(Generated):
    """`public-https`: TCP 443 to the internet, and to nothing an address inside can name."""
    EXCEPT = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16",
              "100.64.0.0/10", "127.0.0.0/8", "224.0.0.0/4", "240.0.0.0/4"]

    def test_it_is_443_to_the_internet_and_to_no_range_that_is_not(self):
        _, k = self.good()
        policy = k.named("shop-prod", "egress-web")
        blocks = [(peer["ipBlock"], rule.get("ports")) for rule in policy["spec"]["egress"] for peer in rule["to"] if "ipBlock" in peer]
        self.assertEqual(blocks, [({"cidr": "0.0.0.0/0", "except": self.EXCEPT}, [{"protocol": "TCP", "port": 443}])])
        pod = k.pod("shop", "prod", "web")
        for name, address, port, protocol, want in (
                ("a public address on 443", "93.184.216.34", 443, "TCP", True),
                ("another one", "1.1.1.1", 443, "TCP", True),
                ("plain http", "93.184.216.34", 80, "TCP", False),
                ("another port", "93.184.216.34", 8443, "TCP", False),
                ("QUIC", "93.184.216.34", 443, "UDP", False),
                ("smtp", "93.184.216.34", 25, "TCP", False),
                ("the cloud metadata address", "169.254.169.254", 443, "TCP", False),
                ("a private 10/8 address", "10.0.0.5", 443, "TCP", False),
                ("the service network", "10.43.0.1", 443, "TCP", False),
                ("a private 172.16/12 address", "172.20.1.1", 443, "TCP", False),
                ("a private 192.168/16 address", "192.168.1.1", 443, "TCP", False),
                ("carrier-grade NAT", "100.64.1.1", 443, "TCP", False),
                ("loopback", "127.0.0.1", 443, "TCP", False),
                ("multicast", str(ipaddress.ip_network("224.0.0.0/4")[251]), 443, "TCP", False),
                ("the reserved block", "240.0.0.1", 443, "TCP", False),
                ("just outside 172.16/12", str(ipaddress.ip_network("172.16.0.0/12").broadcast_address + 2), 443, "TCP", True),
                ("just outside 100.64/10", str(ipaddress.ip_network("100.64.0.0/10").broadcast_address + 2), 443, "TCP", True)):
            with self.subTest(name):
                self.assertIs(k.reaches(pod, outside(address), port, protocol), want)
        # a pod of another project on 443: its address is on the pod network, which is excepted
        self.assertFalse(k.reaches(pod, k.pod("bystander", "prod", "web"), 443))
        self.assertFalse(k.reaches(pod, {"ns": "monitoring", "labels": {}, "ip": POD_ADDRESS}, 443))

    def test_a_component_without_the_alias_has_no_way_to_the_internet(self):
        _, k = self.good()
        self.assertFalse(k.reaches(k.pod("shop", "prod", "mailer"), outside("93.184.216.34"), 443))

    def test_an_instance_cannot_redefine_it(self):
        self.refused(catalog(), "egressTargets['public-https'] shadows", instance_extra={"egressTargets": {"public-https": ["93.184.216.0/24"]}})


VALUES = {
    "project": "charttest", "env": "dev", "protected": True, "hostnames": ["charttest.dev.example.org", "www.charttest.dev.example.org"],
    "components": [
        {"name": "site", "kind": "web", "image": "ghcr.io/example-org/site", "port": 8000, "path": "/",
         "tracingExcludePaths": ["/accounts/confirm/", "/reset/"]},
        {"name": "api", "kind": "web", "image": "ghcr.io/example-org/api", "port": 8080, "path": "/api",
         "hosts": ["charttest.dev.example.org"], "tracingExcludePaths": ["/api/tokens/"]},
        {"name": "jobs", "kind": "worker", "image": "ghcr.io/example-org/jobs"},
    ],
}
MIDDLEWARE = "traefik.ingress.kubernetes.io/router.middlewares"
TRACING = "traefik.ingress.kubernetes.io/router.observability.tracing"


def rendered_docs(values: dict) -> list:
    proc = render(yaml.safe_dump(values))
    if proc.returncode != 0:
        raise AssertionError(proc.stderr)
    return [d for d in yaml.safe_load_all(proc.stdout) if d]


def routes(ingress: dict) -> set:
    return {(rule["host"], p["path"], p["backend"]["service"]["name"]) for rule in ingress["spec"]["rules"] for p in rule["http"]["paths"]}


@unittest.skipUnless(HELM, "helm is not installed here")
class PathsServedWithoutATrace(unittest.TestCase):
    def ingresses(self, values: dict) -> dict:
        return {d["metadata"]["name"]: d for d in rendered_docs(values) if d["kind"] == "Ingress"}

    def test_the_second_ingress_serves_exactly_the_named_paths_from_the_same_component(self):
        found = self.ingresses(VALUES)
        self.assertEqual(sorted(found), ["charttest", "charttest-notrace"])
        main, quiet = found["charttest"], found["charttest-notrace"]
        self.assertEqual(quiet["metadata"]["annotations"][TRACING], "false")
        self.assertNotIn(TRACING, main["metadata"].get("annotations") or {}, "everything else is still traced")
        service = {name: backend for _, path, backend in routes(main) for name in [backend.rsplit("-", 1)[-1]]}
        self.assertEqual(routes(quiet), {
            ("charttest.dev.example.org", "/accounts/confirm/", service["site"]),
            ("charttest.dev.example.org", "/reset/", service["site"]),
            ("charttest.dev.example.org", "/api/tokens/", service["api"]),
            # the api is bound to one host: its path is not served on the other
            ("www.charttest.dev.example.org", "/accounts/confirm/", service["site"]),
            ("www.charttest.dev.example.org", "/reset/", service["site"])})
        self.assertEqual(quiet["spec"]["ingressClassName"], main["spec"]["ingressClassName"])
        self.assertEqual(quiet["metadata"]["labels"], main["metadata"]["labels"],
                         "labelled like the Ingress: an object without the pair's labels is never pruned")
        for rule in quiet["spec"]["rules"]:
            for p in rule["http"]["paths"]:
                self.assertEqual(p["pathType"], "Prefix")
                self.assertEqual(p["backend"]["service"]["port"], {"name": "http"})

    def test_a_path_that_is_not_traced_is_still_behind_the_door(self):
        """The security invariant: on a protected environment the second Ingress carries
        the same basic-auth middleware. Without it every excluded path (the ones whose
        URLs carry tokens) would be the one part of a dev site open to the internet."""
        found = self.ingresses(VALUES)
        guard = found["charttest"]["metadata"]["annotations"][MIDDLEWARE]
        self.assertTrue(guard.endswith("-basic-auth@kubernetescrd"))
        self.assertEqual(found["charttest-notrace"]["metadata"]["annotations"][MIDDLEWARE], guard)
        opened = self.ingresses(dict(VALUES, protected=False, env="prod"))
        self.assertNotIn(MIDDLEWARE, opened["charttest"]["metadata"].get("annotations") or {})
        self.assertEqual(opened["charttest-notrace"]["metadata"]["annotations"], {TRACING: "false"})

    def test_a_custom_domains_certificate_is_named_on_both(self):
        values = dict(VALUES, tlsGroups=[{"managed": True, "secretName": "charttest-custom-tls", "issuer": "letsencrypt",
                                          "hosts": ["charttest.dev.example.org"]}])
        found = self.ingresses(values)
        self.assertEqual(found["charttest-notrace"]["spec"]["tls"], found["charttest"]["spec"]["tls"])

    def test_nothing_declared_renders_no_second_ingress(self):
        values = copy.deepcopy(VALUES)
        for c in values["components"]:
            c.pop("tracingExcludePaths", None)
        self.assertEqual(sorted(self.ingresses(values)), ["charttest"])
        self.assertEqual(sorted(self.ingresses(dict(VALUES, hostnames=[]))), [], "no hostname, no router of either kind")

    def test_the_schema_holds_a_path_to_a_paths_shape(self):
        for bad in ("accounts/", "/a b", "/a#b", "/a?b=1", "", 5):
            with self.subTest(path=bad):
                values = copy.deepcopy(VALUES)
                values["components"][0]["tracingExcludePaths"] = [bad]
                self.assertNotEqual(render(yaml.safe_dump(values)).returncode, 0)
        for bad in ([], "/reset/", ["/reset/", "/reset/"]):
            with self.subTest(value=bad):
                values = copy.deepcopy(VALUES)
                values["components"][0]["tracingExcludePaths"] = bad
                self.assertNotEqual(render(yaml.safe_dump(values)).returncode, 0)


@unittest.skipUnless(HELM, "helm is not installed here")
class TheBasicAuthMiddleware(unittest.TestCase):
    """Rendered where there is an Ingress to guard, and only there (v1.1.0): beside
    nothing, it named a Secret the operator was then asked to provide for no router."""

    def test_it_exists_exactly_where_a_protected_ingress_does(self):
        web = {"name": "site", "kind": "web", "image": "ghcr.io/example-org/site", "port": 8000, "path": "/"}
        worker = {"name": "jobs", "kind": "worker", "image": "ghcr.io/example-org/jobs"}
        for name, protected, components, hostnames, want in (
                ("protected, a web component, a hostname", True, [web, worker], ["charttest.dev.example.org"], True),
                ("protected, no web component", True, [worker], ["charttest.dev.example.org"], False),
                ("protected, a web component, no hostname", True, [web], [], False),
                ("protected, a web component with no port", True, [{k: v for k, v in web.items() if k != "port"}], ["charttest.dev.example.org"], False),
                ("not protected", False, [web], ["charttest.example.org"], False)):
            with self.subTest(name):
                docs = rendered_docs({"project": "charttest", "env": "dev" if protected else "prod", "protected": protected,
                                      "hostnames": hostnames, "components": components})
                kinds = [d["kind"] for d in docs]
                self.assertEqual("Middleware" in kinds, want)
                self.assertEqual("Ingress" in kinds, bool(hostnames) and any(c.get("port") and c["kind"] == "web" for c in components))
                if want:
                    (ingress,) = [d for d in docs if d["kind"] == "Ingress"]
                    self.assertIn(MIDDLEWARE, ingress["metadata"]["annotations"], "an Ingress of a protected environment is never unguarded")


class NoTracePathsTheGeneratorRefuses(Generated):
    def cat(self, **site) -> dict:
        return {"version": 3, "projects": [{"id": "shop", "name": "Shop", "hosted": "self", "environments": {"prod": {}}, "components": [
            dict({"name": "site", "kind": "web", "image": "example/site", "port": 8000, "path": "/"}, **site),
            {"name": "api", "kind": "web", "image": "example/api", "port": 8080, "path": "/api"},
            {"name": "jobs", "kind": "worker", "image": "example/jobs"},
        ]}]}

    def test_a_path_under_the_components_own_is_passed_to_the_chart(self):
        fx = self.generate(self.cat(tracingExcludePaths=["/accounts/confirm/", "/docs/api"]))
        self.assertEqual(fx.proc.returncode, 0, fx.output())
        (app,) = [d for d in fx.box.docs("shop-prod.yaml") if d.get("kind") == "Application"]
        site = next(c for c in app["spec"]["source"]["helm"]["valuesObject"]["components"] if c["name"] == "site")
        self.assertEqual(site["tracingExcludePaths"], ["/accounts/confirm/", "/docs/api"])

    def test_a_path_the_second_ingress_would_route_wrongly_is_refused(self):
        """Traefik prefers the longer rule: `/api/login` excluded on the site would take
        that path away from the api, to a component that does not serve it."""
        for name, change, says in (
                ("under another component's path", lambda c: c["projects"][0]["components"][0].update(tracingExcludePaths=["/api/login"]),
                 ("'/api/login' is routed to component 'api'",)),
                # Traefik matches a plain prefix: the api's `/api` rule already takes `/apidocs`
                ("a path another component's prefix covers", lambda c: c["projects"][0]["components"][0].update(tracingExcludePaths=["/apidocs"]),
                 ("'/apidocs' is routed to component 'api'",)),
                ("another component's whole path", lambda c: c["projects"][0]["components"][0].update(tracingExcludePaths=["/api"]),
                 ("'/api' is routed to component 'api'",)),
                ("outside the component's own path", lambda c: c["projects"][0]["components"][1].update(tracingExcludePaths=["/accounts/"]),
                 ("component 'api'", "'/accounts/' is not a path under the component's own ('/api')")),
                ("the component's whole path", lambda c: c["projects"][0]["components"][1].update(tracingExcludePaths=["/api"]),
                 ("component 'api'", "is not a path under the component's own")),
                ("on a worker", lambda c: c["projects"][0]["components"][2].update(tracingExcludePaths=["/x"]),
                 ("component 'jobs' declares tracingExcludePaths", "not a `kind: web` component")),
                ("a path with a space", lambda c: c["projects"][0]["components"][0].update(tracingExcludePaths=["/a b"]),
                 ("tracingExcludePaths",)),
                ("not a list", lambda c: c["projects"][0]["components"][0].update(tracingExcludePaths="/reset/"),
                 ("tracingExcludePaths",)),
                ("an empty list", lambda c: c["projects"][0]["components"][0].update(tracingExcludePaths=[]),
                 ("tracingExcludePaths",))):
            with self.subTest(name):
                cat = self.cat()
                change(cat)
                self.refused(cat, *says)


if __name__ == "__main__":
    unittest.main(verbosity=2)
