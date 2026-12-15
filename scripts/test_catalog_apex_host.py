#!/usr/bin/env python3
"""A project served at the instance's bare domain (`hostnames: [<domains.primary>]`).

The apex is a hostname like any other under the instance's domains: the platform's
wildcard certificate already names it, so the project gets an Ingress and a probe and no
certificate order of its own. What this would catch: the apex taken for a domain outside
the instance (refused, or sent to an HTTP-01 order that the wildcard makes pointless), a
second project claiming it, or its Ingress rendered without the guard on a protected
environment."""
from __future__ import annotations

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

APEX, DEV_APEX = "example.org", "dev.example.org"     # the fixture instance's two domains


def catalog(prod_hosts, dev_hosts=None, more=()) -> dict:
    envs = {"prod": {"hostnames": prod_hosts}}
    if dev_hosts is not None:
        envs["dev"] = {"enabled": True, "hostnames": dev_hosts}
    site = {"id": "site", "name": "Site", "hosted": "self", "environments": envs,
            "components": [{"name": "web", "kind": "web", "image": "example/site", "port": 8000, "path": "/"}]}
    return {"version": 3, "projects": [site, *more]}


def other(hosts) -> dict:
    return {"id": "other", "name": "Other", "hosted": "self", "environments": {"prod": {"hostnames": hosts}},
            "components": [{"name": "web", "kind": "web", "image": "example/other", "port": 8000, "path": "/"}]}


class TheBareDomain(unittest.TestCase):
    def generate(self, cat: dict) -> Fixture:
        fx = Fixture(yaml.safe_dump(cat, sort_keys=False))
        self.addCleanup(fx.close)
        return fx

    def values(self, fx, name: str) -> dict:
        (app,) = [d for d in fx.box.docs(name) if d.get("kind") == "Application"]
        return app["spec"]["source"]["helm"]["valuesObject"]

    def test_the_wildcard_certificate_names_the_bare_domain(self):
        """Why the project needs no certificate of its own: the SAN is there."""
        cert = (ROOT / "template" / "provisioning" / "clusters" / "platform" / "config" / "cert-manager"
                / "wildcard-certificate.yaml").read_text()
        names = yaml.safe_load(cert.replace("{{domains.primary}}", APEX).replace("{{domains.dev}}", DEV_APEX))["spec"]["dnsNames"]
        self.assertIn(APEX, names)
        self.assertIn("*." + APEX, names, "which also covers the dev domain's own name when it is dev.<primary>")

    def test_it_is_served_by_the_projects_ingress_with_no_certificate_of_its_own(self):
        for written in (APEX, "Example.ORG", "example.org."):
            with self.subTest(written=written):
                fx = self.generate(catalog([written], [DEV_APEX]))
                self.assertEqual(fx.proc.returncode, 0, fx.output())
                prod, dev = self.values(fx, "site-prod.yaml"), self.values(fx, "site-dev.yaml")
                self.assertEqual((prod["hostnames"], prod["tlsGroups"], prod["protected"]), ([APEX], [], False))
                self.assertEqual((dev["hostnames"], dev["tlsGroups"], dev["protected"]), ([DEV_APEX], [], True))
                probed = sorted(t for f in (fx.box.root / "clusters" / "apps").glob("tenant-probe-*.yaml")
                                for d in yaml.safe_load_all(f.read_text()) if d
                                for t in d["spec"]["targets"]["staticConfig"]["static"])
                self.assertEqual(probed, ["https://" + DEV_APEX, "https://" + APEX])

    @unittest.skipUnless(HELM, "helm is not installed here")
    def test_the_chart_renders_its_ingress_and_guards_the_protected_one(self):
        fx = self.generate(catalog([APEX], [DEV_APEX]))
        self.assertEqual(fx.proc.returncode, 0, fx.output())
        for name, host, protected in (("site-prod.yaml", APEX, False), ("site-dev.yaml", DEV_APEX, True)):
            with self.subTest(name):
                proc = render(yaml.safe_dump(self.values(fx, name)))
                self.assertEqual(proc.returncode, 0, proc.stderr)
                docs = [d for d in yaml.safe_load_all(proc.stdout) if d]
                (ingress,) = [d for d in docs if d["kind"] == "Ingress"]
                self.assertEqual([r["host"] for r in ingress["spec"]["rules"]], [host])
                self.assertNotIn("tls", ingress["spec"], "a Secret named here would be looked for in the project's namespace")
                self.assertEqual([d for d in docs if d["kind"] == "Certificate"], [])
                guarded = "traefik.ingress.kubernetes.io/router.middlewares" in (ingress["metadata"].get("annotations") or {})
                self.assertEqual(guarded, protected)
                self.assertEqual(any(d["kind"] == "Middleware" for d in docs), protected)

    def test_it_can_stand_beside_other_names_of_the_project(self):
        fx = self.generate(catalog([APEX, "www." + APEX]))
        self.assertEqual(fx.proc.returncode, 0, fx.output())
        prod = self.values(fx, "site-prod.yaml")
        self.assertEqual((prod["hostnames"], prod["tlsGroups"]), ([APEX, "www." + APEX], []))

    def test_what_is_still_refused(self):
        for name, cat, says in (
                ("two projects claim it", catalog([APEX], more=[other([APEX])]), "claimed by both"),
                ("one project's prod and dev claim it", catalog([APEX], [APEX]), "claimed by both"),
                ("another registrable domain's apex", catalog(["example.net"]), "is outside this instance's domains"),
                ("a name that only ends like it", catalog(["notexample.org"]), "is outside this instance's domains"),
                ("a wildcard under it", catalog(["*." + APEX]), "wildcard hostname"),
                ("one of the platform's own names", catalog(["grafana." + APEX]), "is one of the platform's own")):
            with self.subTest(name):
                fx = self.generate(cat)
                self.assertNotEqual(fx.proc.returncode, 0, "accepted")
                self.assertIn(says, fx.output())
                self.assertEqual(sorted(p.name for p in (fx.box.root / "clusters" / "apps").glob("*.yaml")), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
