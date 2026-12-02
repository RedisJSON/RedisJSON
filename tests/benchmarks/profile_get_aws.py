"""Temporary AWS-only GET profiler; no production module changes."""

import json
import shlex
import subprocess
import time
import uuid
from pathlib import Path


# Runs as root on the dedicated benchmark server. Sampling is separate from
# the ordinary benchmark; its throughput must not be used for regression gates.
SERVER = r'''
import glob, hashlib, json, os, pathlib, shutil, signal, subprocess, sys, time
root=pathlib.Path(sys.argv[1]); pid=int(sys.argv[2]); root.mkdir(exist_ok=True)
choices=[shutil.which('perf')]+glob.glob('/usr/lib/linux-tools/*/perf')
perf=None
for choice in choices:
    if choice and subprocess.run([choice,'--version'],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL).returncode==0:
        perf=choice; break
if perf is None: raise RuntimeError('No working perf executable')
(root/'host.txt').write_text(subprocess.check_output(['uname','-a'],text=True)+subprocess.check_output(['lscpu'],text=True))
for name in ['maps','status','sched']:
    (root/('redis-'+name+'.txt')).write_text(pathlib.Path('/proc',str(pid),name).read_text())
exe=pathlib.Path('/proc',str(pid),'exe')
(root/'server-sha256.txt').write_text(hashlib.sha256(exe.read_bytes()).hexdigest())
probe=subprocess.run([perf,'stat','-e','cycles,instructions','--','sleep','0.1'],capture_output=True,text=True)
(root/'hardware-probe.txt').write_text(probe.stdout+probe.stderr)
events='task-clock,context-switches,cpu-migrations,page-faults'
if probe.returncode==0 and 'not supported' not in probe.stderr and 'not counted' not in probe.stderr:
    events+=',cycles,instructions'
(root/'perf-version.txt').write_text(subprocess.check_output([perf,'--version'],text=True))
children=[]
try:
    for args,logname in [
        ([perf,'record','-e','cpu-clock:u','-F','99','--call-graph','dwarf,8192','-p',str(pid),'-o',str(root/'perf.data')],'record.log'),
        ([perf,'stat','-e',events,'-p',str(pid),'-o',str(root/'stat.txt')],'stat.log')]:
        with (root/logname).open('w') as log:
            children.append(subprocess.Popen(args,stdout=log,stderr=subprocess.STDOUT))
    time.sleep(1)
    if any(p.poll() is not None for p in children): raise RuntimeError('perf failed to attach; inspect record.log/stat.log')
    (root/'ready').touch()
    deadline=time.monotonic()+180
    while not (root/'stop').exists():
        if time.monotonic()>deadline: raise RuntimeError('Profile workload deadline exceeded')
        if any(p.poll() is not None for p in children): raise RuntimeError('perf exited during workload')
        time.sleep(.2)
finally:
    for p in children:
        if p.poll() is None: p.send_signal(signal.SIGINT)
    for p in children:
        try: p.wait(timeout=15)
        except subprocess.TimeoutExpired: p.kill(); p.wait()
for name,args in [('flat.txt',['--no-children']),('callgraph.txt',['--children','-g','graph,0.5,caller'])]:
    with (root/name).open('w') as out:
        subprocess.run([perf,'report','--stdio','--percent-limit','0.1','-i',str(root/'perf.data'),*args],stdout=out,stderr=subprocess.STDOUT,check=True)
if not (root/'perf.data').stat().st_size: raise RuntimeError('Empty perf recording')
subprocess.run(['gzip','-f',str(root/'perf.data')],check=True)
'''


def start(remote, prefix, command, host):
    body = f'{command}\nstatus=$?\nprintf "%s" "$status" > {prefix}.exit\nexit "$status"'
    remote([f'nohup bash -c {shlex.quote(body)} > {prefix}.log 2>&1 < /dev/null &'], host)


def wait(remote, prefix, host, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value, = remote([f'if test -f {prefix}.exit; then cat {prefix}.exit; else echo pending; fi'], host)
        if value.strip() != 'pending':
            if value.strip() != '0':
                log, = remote([f'tail -60 {prefix}.log'], host)
                raise RuntimeError(f'Profile job failed: {log}')
            return
        time.sleep(2)
    raise RuntimeError(f'Profile job timed out: {prefix}')


def prepare(remote):
    prefix = '/tmp/json-get-perf-install'
    # Run installation asynchronously: the existing SSH helper has a 30s timeout.
    start(remote, prefix,
          'sudo -n env DEBIAN_FRONTEND=noninteractive apt-get update && '
          'sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y linux-tools-common linux-tools-generic',
          'server_public_ip')
    wait(remote, prefix, 'server_public_ip', 600)


def profile(directory, spec, inventory, key, pid, remote):
    workloads = {'json_get_fulldoc_jsonsl-yelp_json': ('jsonsl-yelp', 500000),
                 'json_get_fulldoc_jsonsl-yahoo2_json': ('jsonsl-yahoo2', 1000000)}
    name, requests = workloads[spec.stem]
    local = directory / 'profile'; local.mkdir()
    prefix = '/tmp/json-get-profile-' + uuid.uuid4().hex
    server = prefix + '-server'; client = prefix + '-client'
    cli = f'redis-cli -p {int(inventory["port"])}'
    metadata = dict(test=spec.stem, requests=requests, pid=pid, sample_frequency=99,
                    profile_is_separate_from_benchmark=True)
    (local/'metadata.json').write_text(json.dumps(metadata, indent=2))
    start(remote, server, 'sudo -n python3 -c ' + shlex.quote(SERVER) +
          f' {server} {int(pid)}', 'server_public_ip')
    try:
        deadline = time.monotonic() + 30
        while True:
            ready, = remote([f'if test -f {server}/ready; then echo ready; elif test -f {server}.exit; then echo failed; else echo pending; fi'], 'server_public_ip')
            if ready.strip() == 'ready': break
            if ready.strip() == 'failed': wait(remote, server, 'server_public_ip', 1)
            if time.monotonic() > deadline: raise RuntimeError('perf readiness timeout')
            time.sleep(1)
        remote([f'{cli} CONFIG RESETSTAT'], 'server_public_ip')
        cmd = shlex.join(['redis-benchmark', '-h', inventory['server_private_ip'],
                         '-p', str(inventory['port']), '--csv', '-c', '16', '-n', str(requests),
                         '--threads', '2', '-P', '1', 'JSON.GET', name, '$'])
        start(remote, client, cmd, 'client_public_ip')
        wait(remote, client, 'client_public_ip', 150)
        raw, stats = remote([f'{cli} --raw INFO commandstats', f'{cli} --raw INFO cpu'], 'server_public_ip')
        (local/'commandstats.txt').write_text(raw); (local/'cpu.txt').write_text(stats)
        line = next(x for x in raw.splitlines() if x.startswith('cmdstat_json.get:'))
        counters = dict(x.split('=') for x in line.split(':', 1)[1].split(','))
        if int(counters['calls']) != requests or int(counters['failed_calls']) != 0:
            raise RuntimeError(f'Unexpected profiled command counts: {line}')
        output, = remote([f'cat {client}.log'], 'client_public_ip')
        (local/'benchmark.csv').write_text(output)
    finally:
        remote([f'sudo -n touch {server}/stop'], 'server_public_ip')
        try:
            wait(remote, server, 'server_public_ip', 90)
        finally:
            archive = server + '.tar.gz'
            remote([f'sudo -n tar czf {archive} -C /tmp {Path(server).name} {Path(server).name}.log; '
                    f'sudo -n chmod 644 {archive}'], 'server_public_ip')
            subprocess.run(['scp', '-q', '-o', 'StrictHostKeyChecking=no', '-o', 'ConnectTimeout=15',
                            '-i', str(key), f'{inventory["user"]}@{inventory["server_public_ip"]}:{archive}',
                            str(local/'server-profile.tar.gz')], check=True, timeout=180)
    print(f'Profiling captured: {spec.stem} {directory.name}', flush=True)
