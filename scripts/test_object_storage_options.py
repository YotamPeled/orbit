#!/usr/bin/env python3
"""objectStorage.region and objectStorage.pathStyle: two optional fields for a store whose
host does not start with its region, or that addresses a bucket as a host label. Absent,
an instance renders what it always rendered (region = first label of the endpoint's host,
path-style addressing). The backup scripts' side of `region` is in test_db_backup.py."""
from __future__ import annotations

import json
import pathlib
import shutil
import sys
import tempfile
import unittest

import yaml

sys.dont_write_bytecode = True
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import test_instance_init as base  # noqa: E402

STORE = {"endpoint": "https://fsn1.fixture-objects.org", "buckets": {"platform": "fixtureplatform"}}


def rendered(test, storage: dict):
    tmp = pathlib.Path(tempfile.mkdtemp())
    test.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
    cfg = json.loads(json.dumps(base.BASE_CONFIG))
    cfg["objectStorage"] = storage
    fx = base.InitFixture(tmp, cfg)
    return fx, fx.run()


def loki_s3(fx) -> dict:
    for doc in yaml.safe_load_all(fx.rendered("platform/apps/loki.yaml").read_text()):
        helm = (((doc or {}).get("spec") or {}).get("source") or {}).get("helm") or {}
        if helm:
            values = helm.get("valuesObject", helm.get("values"))
            values = yaml.safe_load(values) if isinstance(values, str) else values
            return values["loki"]["storage"]["s3"]
    raise AssertionError("no Loki values were rendered")


class StorageOptions(unittest.TestCase):
    def test_absent_is_what_every_release_rendered(self):
        fx, proc = rendered(self, dict(STORE))
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        s3 = loki_s3(fx)
        self.assertEqual(s3["region"], "fsn1", "the first label of the endpoint's host")
        self.assertIs(s3["s3ForcePathStyle"], True)
        self.assertIn("              s3ForcePathStyle: true\n", fx.rendered("platform/apps/loki.yaml").read_text(),
                      "byte for byte the line v1.0.6 rendered")
        want = {str(f): f.read_text() for f in fx.files()}
        same, proc = rendered(self, dict(STORE, region="fsn1", pathStyle=True))
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual({str(f).replace(str(same.root), str(fx.root)): f.read_text() for f in same.files()}, want,
                         "naming the defaults changes nothing")

    def test_the_named_region_and_addressing_reach_loki(self):
        for storage, region, path_style in ((dict(STORE, region="eu-central-1"), "eu-central-1", True),
                                            (dict(STORE, region="auto"), "auto", True),
                                            (dict(STORE, pathStyle=False), "fsn1", False),
                                            (dict(STORE, region="us-east-1", pathStyle=False), "us-east-1", False),
                                            (dict(STORE, pathStyle=True), "fsn1", True)):
            with self.subTest(storage=storage):
                fx, proc = rendered(self, storage)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                s3 = loki_s3(fx)
                self.assertEqual(s3["region"], region)
                self.assertIs(s3["s3ForcePathStyle"], path_style)
                self.assertEqual(s3["endpoint"], STORE["endpoint"], "the endpoint is not rewritten")

    def test_a_region_that_is_not_a_name_is_refused_by_field(self):
        for bad in ("EU-Central", "eu central", "eu.central", "-eu", "eu-", "", "a" * 64, "eu\ncentral", "{{x}}",
                    "$(id)", True, 1, None, ["fsn1"], {"name": "fsn1"}):
            with self.subTest(region=bad):
                fx, proc = rendered(self, dict(STORE, region=bad))
                self.assertNotEqual(proc.returncode, 0, "accepted")
                self.assertIn("objectStorage.region is not a region name", proc.stderr)
                self.assertEqual(fx.files(), [], "a refused config writes nothing")
                if isinstance(bad, str) and len(bad) > 3:
                    self.assertNotIn(bad, proc.stderr, "the value is not repeated")

    def test_path_style_is_a_boolean_and_nothing_else(self):
        """The word in quotes is a string, and any non-empty string is true to whoever
        tests it: `pathStyle: "false"` would address the bucket the other way round."""
        for bad in ("false", "true", "no", 0, 1, None, [], "virtual"):
            with self.subTest(pathStyle=bad):
                fx, proc = rendered(self, dict(STORE, pathStyle=bad))
                self.assertNotEqual(proc.returncode, 0, "accepted")
                self.assertIn("objectStorage.pathStyle is not true or false", proc.stderr)
                self.assertEqual(fx.files(), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
