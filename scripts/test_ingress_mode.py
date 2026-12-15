#!/usr/bin/env python3
"""ingress.mode: how the internet reaches Traefik. `direct` (the default, and what an
instance with no `ingress` block gets) is the node's own 80/443; `cloudflare-tunnel` is
one switch for three things that are only safe together: the cloudflared Deployment
with its policies, the policy that closes Traefik to everything but the tunnel, and
Traefik as a ClusterIP Service that trusts X-Forwarded-* from the pod network.

What each test would catch:
  * a tunnel artifact in a direct render (an instance upgrading core gets a tunnel it
    never asked for), or one of the three parts rendered without the others;
  * a value that is not one of the two words read as either;
  * a hardening line lost from the manifests;
  * the loader or the port-forward pin the verify stages use in tunnel mode."""
from __future__ import annotations

import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest

import yaml

sys.dont_write_bytecode = True
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import test_instance_init as base  # noqa: E402

ROOT = pathlib.Path(__file__).resolve().parents[1]
LIB = ROOT / "scripts" / "lib-instance.sh"
INIT = base._INIT_MODULE

TUNNEL_FILES = ["platform/config/cloudflared/deployment.yaml", "platform/config/cloudflared/namespace.yaml",
                "platform/config/cloudflared/netpol.yaml", "platform/config/traefik/netpol.yaml"]
# What a pod that talks to the internet must not reach: the private ranges, link-local
# (the cloud metadata address), carrier-grade NAT, loopback, multicast, reserved.
NOT_THE_INTERNET = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16",
                    "100.64.0.0/10", "127.0.0.0/8", "224.0.0.0/4", "240.0.0.0/4"]
WITH_BUCKET = {"objectStorage": {"endpoint": "https://fsn1.fixture-objects.org", "buckets": {"platform": "fixtureplatform"}}}


def rendered(test: unittest.TestCase, patch: dict):
    tmp = pathlib.Path(tempfile.mkdtemp())
    test.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
    cfg = json.loads(json.dumps(base.BASE_CONFIG))
    cfg.update(patch)
    fx = base.InitFixture(tmp, cfg)
    return fx, fx.run()


def tree(fx) -> dict:
    return {str(f.relative_to(fx.root / "clusters")): f.read_text() for f in fx.files()}


def traefik_values(fx) -> dict:
    for doc in yaml.safe_load_all(fx.rendered("platform/apps/traefik.yaml").read_text()):
        helm = (((doc or {}).get("spec") or {}).get("source") or {}).get("helm") or {}
        if doc.get("kind") == "Application" and doc["metadata"]["name"] == "traefik" and helm:
            values = helm.get("valuesObject", helm.get("values"))
            return yaml.safe_load(values) if isinstance(values, str) else values
    raise AssertionError("no traefik Application with helm values was rendered")


def docs(fx, rel: str) -> list:
    return [d for d in yaml.safe_load_all(fx.rendered(rel).read_text()) if d]


class DirectIsTheDefault(unittest.TestCase):
    def test_absent_and_direct_render_the_same_tree_with_no_tunnel_in_it(self):
        absent, p0 = rendered(self, {})
        self.assertEqual(p0.returncode, 0, p0.stdout + p0.stderr)
        want = tree(absent)
        for patch in ({"ingress": {"mode": "direct"}}, {"ingress": {}}):
            with self.subTest(patch=patch):
                fx, proc = rendered(self, patch)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                self.assertEqual(tree(fx), want)
        self.assertEqual([f for f in want if "cloudflared" in f or f.startswith("platform/config/traefik/")], [])
        self.assertFalse(any("cloudflared" in text for text in want.values()), "a direct tree names no tunnel")
        self.assertFalse(any("orbit:ingress" in text or "orbit:end-ingress" in text for text in want.values()),
                         "a marker line reached a rendered file")
        values = traefik_values(absent)
        self.assertEqual(values["service"]["type"], "LoadBalancer")
        self.assertEqual(values["service"]["spec"]["externalTrafficPolicy"], "Local")
        self.assertNotIn("forwardedHeaders", values["ports"]["websecure"],
                         "direct: a client could name its own address in X-Forwarded-For")

    def test_a_legacy_instance_never_gets_a_tunnel(self):
        """An instance with no `features:` block has every feature whose needs are met
        turned on for it. The tunnel is not a feature, so neither that rule nor every
        feature set to true can turn it on."""
        registry = yaml.safe_load((ROOT / "template" / "provisioning" / "features.yaml").read_text())["features"]
        every = {name: True for name in registry if name != "core"}
        self.assertIn("logs", every)
        self.assertNotIn("cloudflare-tunnel", registry, "a feature is turned on for an instance that never named it")
        for name, patch in (("no features block, with a bucket", dict(WITH_BUCKET)),
                            ("every feature on", dict(WITH_BUCKET, features=every))):
            with self.subTest(name):
                fx, proc = rendered(self, patch)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                got = tree(fx)
                self.assertTrue(any(f.endswith("apps/loki.yaml") for f in got), "the fixture did turn features on")
                self.assertEqual([f for f in got if "cloudflared" in f or f.startswith("platform/config/traefik/")], [])
                self.assertEqual(traefik_values(fx)["service"]["type"], "LoadBalancer")


class TheTunnelIsOneSwitch(unittest.TestCase):
    def setUp(self):
        self.direct, p0 = rendered(self, {})
        self.tunnel, p1 = rendered(self, {"ingress": {"mode": "cloudflare-tunnel"}})
        self.assertEqual((p0.returncode, p1.returncode), (0, 0), p1.stdout + p1.stderr)

    def test_it_adds_the_four_files_and_changes_traefik_and_nothing_else(self):
        direct, tunnel = tree(self.direct), tree(self.tunnel)
        self.assertEqual(sorted(set(tunnel) - set(direct)), TUNNEL_FILES)
        self.assertEqual(set(direct) - set(tunnel), set())
        self.assertEqual(sorted(f for f in direct if direct[f] != tunnel[f]), ["platform/apps/traefik.yaml"])
        self.assertFalse(any("orbit:ingress" in text or "orbit:end-ingress" in text for text in tunnel.values()))

    def test_traefik_has_no_door_on_the_node_and_trusts_only_the_pod_network(self):
        values = traefik_values(self.tunnel)
        self.assertEqual(values["service"]["type"], "ClusterIP")
        self.assertNotIn("externalTrafficPolicy", json.dumps(values["service"]),
                         "a ClusterIP Service with externalTrafficPolicy is refused by the API server")
        self.assertEqual(values["ports"]["websecure"]["forwardedHeaders"], {"trustedIPs": ["10.42.0.0/16"]})
        self.assertNotIn("insecure", json.dumps(values["ports"]["websecure"]["forwardedHeaders"]))
        # everything else Traefik is told is the same in both modes
        other = traefik_values(self.direct)
        for v in (values, other):
            v.pop("service"); v["ports"]["websecure"].pop("forwardedHeaders", None)
        self.assertEqual(values, other)

    def test_switching_back_takes_every_tunnel_file_away_again(self):
        want = tree(self.direct)
        self.tunnel.write_config({"ingress": {"mode": "direct"}})
        proc = self.tunnel.run()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(tree(self.tunnel), want)
        self.tunnel.write_config({"ingress": {"mode": "cloudflare-tunnel"}})
        self.assertEqual(self.tunnel.run().returncode, 0)
        self.assertEqual(sorted(set(tree(self.tunnel)) - set(want)), TUNNEL_FILES)

    def test_cloudflared_runs_with_nothing_it_does_not_need(self):
        (dep,) = docs(self.tunnel, "platform/config/cloudflared/deployment.yaml")
        self.assertEqual((dep["kind"], dep["metadata"]["namespace"]), ("Deployment", "cloudflared"))
        pod = dep["spec"]["template"]["spec"]
        (c,) = pod["containers"]
        self.assertIs(pod["automountServiceAccountToken"], False)
        self.assertIs(pod["securityContext"]["runAsNonRoot"], True)
        self.assertNotEqual(pod["securityContext"]["runAsUser"], 0)
        self.assertEqual(pod["securityContext"]["seccompProfile"], {"type": "RuntimeDefault"})
        self.assertIs(c["securityContext"]["allowPrivilegeEscalation"], False)
        self.assertIs(c["securityContext"]["readOnlyRootFilesystem"], True)
        self.assertEqual(c["securityContext"]["capabilities"], {"drop": ["ALL"]})
        self.assertNotIn("hostNetwork", pod)
        self.assertNotIn("hostPort", json.dumps(pod))
        self.assertIn("memory", c["resources"]["limits"])
        self.assertIn("--no-autoupdate", c["args"])
        self.assertRegex(c["image"], r"^[a-z0-9./-]+:\d{4}\.\d+\.\d+$", "a pinned release, never latest")
        # the tunnel's credential comes from a Secret by name; no value is in the tree
        (token,) = [e for e in c["env"] if e["name"] == "TUNNEL_TOKEN"]
        self.assertEqual(token, {"name": "TUNNEL_TOKEN", "valueFrom": {"secretKeyRef": {"name": "cloudflared-tunnel-token", "key": "token"}}})
        self.assertNotIn("--token", " ".join(c["args"]), "a token on the command line is readable in the pod spec")
        (ns,) = docs(self.tunnel, "platform/config/cloudflared/namespace.yaml")
        self.assertEqual((ns["kind"], ns["metadata"]["name"]), ("Namespace", "cloudflared"))

    def test_cloudflared_reaches_dns_traefik_and_the_internet_and_nothing_reaches_it(self):
        (pol,) = docs(self.tunnel, "platform/config/cloudflared/netpol.yaml")
        spec = pol["spec"]
        self.assertEqual(pol["metadata"]["namespace"], "cloudflared")
        self.assertEqual(spec["podSelector"], {})
        self.assertEqual(sorted(spec["policyTypes"]), ["Egress", "Ingress"])
        self.assertEqual(spec.get("ingress") or [], [], "the tunnel dials out; nothing dials it")
        blocks = [to["ipBlock"] for rule in spec["egress"] for to in rule.get("to", []) if "ipBlock" in to]
        self.assertEqual(len(blocks), 1)
        self.assertEqual(blocks[0]["cidr"], "0.0.0.0/0")
        self.assertEqual(sorted(blocks[0]["except"]), sorted(NOT_THE_INTERNET))
        internet = next(r for r in spec["egress"] if any("ipBlock" in to for to in r["to"]))
        self.assertEqual(sorted((p["protocol"], p["port"]) for p in internet["ports"]), [("TCP", 443), ("TCP", 7844), ("UDP", 7844)])
        # inside the cluster: the resolver and Traefik's websecure port, by namespace AND pod
        inside = [r for r in spec["egress"] if r is not internet]
        for rule in inside:
            for to in rule["to"]:
                self.assertIn("namespaceSelector", to)
                self.assertTrue(to["namespaceSelector"].get("matchLabels"), "an empty selector is every namespace")
        traefik = next(r for r in inside if any(to["namespaceSelector"]["matchLabels"].get("kubernetes.io/metadata.name") == "traefik" for to in r["to"]))
        self.assertEqual(traefik["ports"], [{"protocol": "TCP", "port": 8443}])
        self.assertTrue(all(to.get("podSelector", {}).get("matchLabels") for to in traefik["to"]))
        self.assertTrue(all(rule.get("ports") for rule in spec["egress"]), "a rule with no port is every port")

    def test_traefik_takes_requests_from_the_tunnel_and_scrapes_from_prometheus_only(self):
        (pol,) = docs(self.tunnel, "platform/config/traefik/netpol.yaml")
        spec = pol["spec"]
        self.assertEqual(pol["metadata"]["namespace"], "traefik")
        self.assertEqual(spec["policyTypes"], ["Ingress"], "Traefik's way out to the pods it routes to is not narrowed")
        self.assertNotIn("ipBlock", json.dumps(spec), "no address range is let in: the node's own network is not the tunnel")
        doors = {}
        for rule in spec["ingress"]:
            self.assertTrue(rule.get("ports"))
            for peer in rule["from"]:
                self.assertTrue(peer["namespaceSelector"]["matchLabels"] and peer["podSelector"]["matchLabels"],
                                "a peer is a pod in a namespace, never a whole namespace or every pod")
                ns = peer["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"]
                doors[ns] = sorted((p["protocol"], p["port"]) for p in rule["ports"])
        self.assertEqual(doors, {"cloudflared": [("TCP", 8443)], "monitoring": [("TCP", 9100)]})


class WhatIsNotAMode(unittest.TestCase):
    def test_anything_but_the_two_words_is_refused_and_nothing_is_written(self):
        for bad in ("tunnel", "Direct", "DIRECT", "cloudflare", "cloudflare-tunnel ", "cloudflare_tunnel", "nodeport",
                    "", None, True, 1, ["direct"], {"mode": "direct"}):
            with self.subTest(mode=bad):
                fx, proc = rendered(self, {"ingress": {"mode": bad}})
                self.assertNotEqual(proc.returncode, 0, "accepted")
                self.assertIn("ingress.mode is not accepted — NOTHING was written", proc.stderr)
                self.assertEqual(fx.files(), [])
                if isinstance(bad, str) and bad not in ("", "tunnel", "cloudflare"):
                    self.assertNotIn(repr(bad), proc.stderr, "what a hand typed is not repeated")

    def test_an_ingress_block_of_another_shape_is_refused(self):
        for bad in ("cloudflare-tunnel", ["cloudflare-tunnel"], True,
                    {"mode": "cloudflare-tunnel", "trustedIPs": ["0.0.0.0/0"]}, {"mode": "direct", "tunnel": True},
                    {"Mode": "cloudflare-tunnel"}):
            with self.subTest(ingress=bad):
                fx, proc = rendered(self, {"ingress": bad})
                self.assertNotEqual(proc.returncode, 0, "accepted")
                self.assertIn("ingress must be a map with the one key `mode` — NOTHING was written", proc.stderr)
                self.assertEqual(fx.files(), [])


class TheMarkers(unittest.TestCase):
    """`# orbit:ingress <mode>` ... `# orbit:end-ingress` in a staged file: the lines of
    the other mode are cut, the marker lines never reach the tree."""
    TEXT = "a\n  # orbit:ingress direct\n  d\n  # orbit:end-ingress\n  # orbit:ingress cloudflare-tunnel\n  t\n  # orbit:end-ingress\nz\n"

    def test_each_mode_keeps_its_own_lines_and_the_unmarked_ones(self):
        self.assertEqual(INIT.apply_ingress_blocks(self.TEXT, "direct"), "a\n  d\nz\n")
        self.assertEqual(INIT.apply_ingress_blocks(self.TEXT, "cloudflare-tunnel"), "a\n  t\nz\n")
        self.assertEqual(INIT.apply_ingress_blocks("no marker\n", "direct"), "no marker\n")

    def test_a_marker_that_cannot_be_read_refuses_the_run(self):
        """Left in place it would be a YAML comment, and both modes' lines would render."""
        for name, text, says in (
                ("an unknown mode", "# orbit:ingress nodeport\nx\n# orbit:end-ingress\n", "names no ingress mode"),
                ("a block inside a block", "# orbit:ingress direct\n# orbit:ingress cloudflare-tunnel\nx\n# orbit:end-ingress\n# orbit:end-ingress\n", "inside another one"),
                ("an end with no block", "x\n# orbit:end-ingress\n", "closes a block that is not open"),
                ("a block never closed", "# orbit:ingress direct\nx\n", "is never closed"),
                ("no mode named", "# orbit:ingress\nx\n# orbit:end-ingress\n", "cannot be read"),
                ("two modes named", "# orbit:ingress direct cloudflare-tunnel\nx\n# orbit:end-ingress\n", "cannot be read")):
            with self.subTest(name):
                with self.assertRaises(SystemExit) as raised:
                    INIT.apply_ingress_blocks(text, "direct", "fixture.yaml")
                self.assertIn(says, str(raised.exception))
                self.assertIn("fixture.yaml", str(raised.exception))

    def test_every_staged_marker_is_one_the_scaffolder_reads(self):
        """A marker in a file the tunnel gate drops, or one spelled another way, would be
        a comment in the tree."""
        marked = []
        for f in sorted((ROOT / "template" / "provisioning").rglob("*")):
            if f.is_file() and "orbit:ingress" in f.read_text(errors="replace"):
                marked.append(str(f.relative_to(ROOT / "template" / "provisioning")))
                for mode in INIT.INGRESS_MODES:
                    self.assertNotIn("orbit:", "\n".join(l for l in INIT.apply_ingress_blocks(f.read_text(), mode).splitlines() if "ingress" in l and "orbit:" in l))
        self.assertEqual(marked, ["clusters/platform/apps/traefik.yaml"])


CONFIG = textwrap.dedent("""\
    instance:
      name: exampleorg
    git:
      repoUrl: git@github.com:exampleorg/exampleorg-platform.git
      branch: main
      github_org: exampleorg
    domains:
      primary: example.test
      dev: dev.example.test
      dnsZones: [example.test]
    registry: ghcr.io/exampleorg
    nodes:
      - name: org-node-1
        ip: 192.168.1.50
        role: control-plane
    """)

FAKE_KUBECTL = r'''#!/usr/bin/env bash
echo "$*" >> "$FAKE_LOG"
case "${FAKE_FORWARD:-ok}" in
  ok) echo "Forwarding from 127.0.0.1:45123 -> 8443"; echo "$$" > "$FAKE_LOG.pid"; exec sleep 300;;
  ipv6) echo "Forwarding from [::1]:45123 -> 8443"; exec sleep 300;;
  other-port) echo "Forwarding from 127.0.0.1:45123 -> 8000"; exec sleep 300;;
  words) echo "Forwarding from 127.0.0.1:45123; id -> 8443"; exec sleep 300;;
  dies) echo "error: unable to forward" >&2; exit 1;;
esac
'''


def in_a_stage(test: unittest.TestCase, body: str, ingress: str = "", **env):
    """Run `body` in a shell that sourced the loader, with a kubectl of the test's own."""
    tmp = pathlib.Path(tempfile.mkdtemp())
    test.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
    (tmp / "config.yaml").write_text(CONFIG + ingress)
    (tmp / "bin").mkdir()
    stub = tmp / "bin" / "kubectl"
    stub.write_text(FAKE_KUBECTL)
    stub.chmod(0o755)
    e = dict(os.environ, ORBIT_INSTANCE_CONFIG=str(tmp / "config.yaml"), HOME=str(tmp), FAKE_LOG=str(tmp / "kubectl.log"),
             PATH=f"{tmp / 'bin'}{os.pathsep}{os.environ['PATH']}", **env)
    e.pop("ORBIT_INGRESS_MODE", None)
    proc = subprocess.run(["bash", "-c", f'. "{LIB}" || exit 97\n{body}'], env=e, capture_output=True, text=True, timeout=90)
    log = tmp / "kubectl.log"
    return proc, (log.read_text().splitlines() if log.exists() else []), tmp


class TheLoader(unittest.TestCase):
    def test_it_exports_the_mode_and_direct_when_there_is_none(self):
        for ingress, want in (("", "direct"), ("ingress:\n  mode: direct\n", "direct"), ("ingress: {}\n", "direct"),
                              ("ingress:\n  mode: cloudflare-tunnel\n", "cloudflare-tunnel")):
            with self.subTest(ingress=ingress):
                proc, _, _ = in_a_stage(self, 'printf %s "$ORBIT_INGRESS_MODE"', ingress)
                self.assertEqual((proc.returncode, proc.stdout), (0, want), proc.stderr)

    def test_it_refuses_what_the_scaffolder_refuses_by_field(self):
        for ingress in ("ingress:\n  mode: tunnel\n", "ingress:\n  mode: Cloudflare-Tunnel\n", "ingress: cloudflare-tunnel\n",
                        "ingress:\n  mode: [direct]\n", "ingress:\n  mode: direct\n  extra: 1\n",
                        "ingress:\n  mode: \"direct; id\"\n", "ingress:\n  mode: null\n"):
            with self.subTest(ingress=ingress):
                proc, _, _ = in_a_stage(self, 'printf %s "$ORBIT_INGRESS_MODE"', ingress)
                self.assertEqual(proc.returncode, 97, "a stage ran on a mode that is not one")
                self.assertEqual(proc.stdout, "")
                self.assertIn("ingress", proc.stderr)
                self.assertNotIn("id", proc.stderr.replace("field", "").replace("override", ""))


class ThePinInTunnelMode(unittest.TestCase):
    """With no door on the node a stage pins its request to this instance's ingress
    through `kubectl port-forward` to Traefik's websecure port."""

    def test_one_forward_to_traefik_on_loopback_serves_the_whole_stage(self):
        proc, calls, _ = in_a_stage(self, 'orbit_ingress_forward; a=$?; orbit_ingress_forward; echo "$a $? $ORBIT_INGRESS_FORWARD_PORT"')
        self.assertEqual(proc.stdout.strip(), "0 0 45123", proc.stderr)
        self.assertEqual(calls, ["-n traefik port-forward --address 127.0.0.1 deploy/traefik :8443"],
                         "one forward, bound to loopback only, to the websecure port")

    def test_the_forward_ends_with_the_stage(self):
        proc, _, tmp = in_a_stage(self, 'orbit_ingress_forward && echo up')
        self.assertEqual(proc.stdout.strip(), "up", proc.stderr)
        pid = int((tmp / "kubectl.log.pid").read_text())
        import time
        for _ in range(50):
            if not pathlib.Path(f"/proc/{pid}").exists():
                break
            time.sleep(0.1)
        self.assertFalse(pathlib.Path(f"/proc/{pid}").exists(), "the port-forward outlived the stage that opened it")

    def test_no_forward_means_no_port_and_the_caller_is_told(self):
        """What a stage does with a non-zero answer is to not send its request: a port that
        is not exactly the one kubectl printed for 127.0.0.1 -> 8443 is no port."""
        for how in ("dies", "ipv6", "other-port", "words"):
            with self.subTest(how=how):
                proc, _, _ = in_a_stage(self, 'orbit_ingress_forward; echo "$? [$ORBIT_INGRESS_FORWARD_PORT]"', FAKE_FORWARD=how)
                self.assertEqual(proc.stdout.strip(), "1 []", proc.stderr)

    def test_every_stage_that_pins_a_request_pins_it_to_the_forward_in_tunnel_mode(self):
        """Stages 2, 3, 5 and 6 send a request (three of them with a credential) to this
        instance's ingress by address. In tunnel mode the node's address has no door: the
        tunnel branch of each names the forward's port and never the node's address."""
        for stage in ("stage2.sh", "stage3.sh", "stage5-platform.sh", "stage6-live.sh"):
            with self.subTest(stage=stage):
                text = (ROOT / "scripts" / "verify" / stage).read_text()
                self.assertIn("orbit_ingress_forward", text)
                self.assertNotRegex(text, r"\$\(\s*orbit_ingress_forward", "called in a subshell the port would be lost")
                tunnel_lines = [l for l in text.splitlines() if "ORBIT_INGRESS_FORWARD_PORT" in l]
                self.assertTrue(tunnel_lines)
                for line in tunnel_lines:
                    self.assertIn("127.0.0.1:$ORBIT_INGRESS_FORWARD_PORT", line)
                    self.assertNotIn("--resolve", line)
                    self.assertNotRegex(line, r"\$(ORBIT_NODE_IP|ORBIT_CONTROL_PLANE_IP|IP)\b")


if __name__ == "__main__":
    unittest.main(verbosity=2)
