"""Tests for v1.0.6 agent ergonomics improvements:
- InfoInhibitor (severity=none) filtered from orbit_alerts_active
- orbit_deploy_reconcile step summary names applied objects directly
"""
from __future__ import annotations

from orbitd import applier
from orbitd.tools_operator.reconcile import _summary
from orbitd.tools_viewer.alerts_active import _active


def test_alerts_active_filters_info_inhibitor_noise():
    info_inhibitor = {
        "labels": {"alertname": "InfoInhibitor", "severity": "none", "namespace": "demo-dev"},
        "status": {"state": "active", "silencedBy": []},
    }
    watchdog = {
        "labels": {"alertname": "Watchdog", "severity": "none"},
        "status": {"state": "active", "silencedBy": []},
    }
    real_alert = {
        "labels": {"alertname": "OrbitSiteDown", "severity": "critical"},
        "status": {"state": "active", "silencedBy": []},
    }
    assert _active(info_inhibitor) is False
    assert _active(watchdog) is True
    assert _active(real_alert) is True


def test_reconcile_summary_names_applied_objects():
    cm = applier.ObjectRef(api_version="v1", kind="ConfigMap", namespace="monitoring", name="dash-demo-prod")
    ns = applier.ObjectRef(api_version="v1", kind="Namespace", namespace="", name="demo-prod")
    results = [
        applier.ObjectResult(ref=cm, result="applied"),
        applier.ObjectResult(ref=ns, result="unchanged"),
    ]
    line = _summary(results, dry=True)
    assert line.startswith("dryRun=All: ")
    assert "1 applied (ConfigMap monitoring/dash-demo-prod)" in line
    assert "1 unchanged" in line
