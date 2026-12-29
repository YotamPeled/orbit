#!/usr/bin/env python3
"""Collects the license texts of every library inside the program: dist/THIRD-PARTY-LICENSES.txt."""
import collections,glob,json,os,subprocess
J=lambda *a: json.loads(subprocess.run(["cargo","metadata","--format-version","1","--locked",*a],capture_output=True,text=True,check=True).stdout)
E={**os.environ}; seen=collections.OrderedDict(); names={}; bare=[]
T=[]
for t in("x86_64-unknown-linux-gnu","aarch64-unknown-linux-gnu"): T+=[p for p in J("--filter-platform",t)["packages"]]
P={p["id"]:p for p in T if p["source"]}
for p in sorted(P.values(),key=lambda p:p["name"]):
    d=os.path.dirname(p["manifest_path"]); n=f"{p['name']} {p['version']} ({p['license'] or p['license_file']})"
    fs=sorted(f for f in glob.glob(d+"/*")+glob.glob(d+"/LICENSES/*") if os.path.isfile(f) and os.path.basename(f).upper().startswith(("LICENSE","LICENCE","COPYING","NOTICE","UNLICENSE","COPYRIGHT")))
    if not fs: bare.append(n)
    for f in fs: seen.setdefault(open(f,errors="replace").read().strip(),[]).append(n)
o=open("dist/THIRD-PARTY-LICENSES.txt","w")
o.write("Orbit contains the libraries below, each under its own license.\nAlso inside: Apache ECharts (Apache-2.0, Copyright the Apache Software Foundation) and Liberation Sans (SIL Open Font License 1.1).\n")
for n in ("assets/LiberationSans-LICENSE",): seen.setdefault(open(n).read().strip(),[]).append("Liberation Sans")
if bare: o.write("\nNo license text in the package, only the name of the license:\n"+"\n".join(bare)+"\n")
for t,n in seen.items(): o.write("\n"+"="*80+"\n"+"\n".join(dict.fromkeys(n))+"\n"+"-"*80+"\n"+t+"\n")
print(len(P),"libraries;",len(bare),"without a text;",collections.Counter(p["license"] for p in P.values()).most_common(40))
