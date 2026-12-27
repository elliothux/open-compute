#!/usr/bin/env python3
"""Build once; run every selected case once, then repeat only audited timing cases."""

import argparse
import errno
from collections import namedtuple
import concurrent.futures
from contextlib import nullcontext
from functools import partial
import hashlib
import json
import os
from pathlib import Path
import platform
import re
try:
    import resource
except ImportError:
    resource = None
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid

# This CLI imports repository-local policy; keep disposable bytecode out of the source tree.
sys.dont_write_bytecode = True
from gate_cases import (
    ONCE,
    SERVICE_PROCESS_CASES,
    SERVICE_PROCESS_TARGET,
    TIMING,
    service_process_cases,
    target_once,
    target_timing,
    validate_registry,
)

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_JOBS = min(4, os.cpu_count() or 1)
CI_PROGRESS_LOCK = threading.RLock()
_ORIGINAL_SUBPROCESS_RUN = subprocess.run
_CHILD_CPU_LOCK = threading.Lock()
_CHILD_CPU_SECONDS = 0.0


def _win_long_path(path):
    """Return an extended-length path on Windows so deep trees avoid MAX_PATH errors."""
    text = str(path)
    if sys.platform != 'win32' or text.startswith('\\\\?\\') or not os.path.isabs(text):
        return text
    normalized = os.path.normpath(text)
    if normalized.startswith('\\\\'):
        return '\\\\?\\UNC\\' + normalized[2:]
    return '\\\\?\\' + normalized


def _record_child_cpu_seconds(seconds):
    global _CHILD_CPU_SECONDS
    with _CHILD_CPU_LOCK:
        _CHILD_CPU_SECONDS += seconds


def _windows_process_cpu_seconds(handle):
    import ctypes
    from ctypes import wintypes

    get_process_times = ctypes.windll.kernel32.GetProcessTimes
    get_process_times.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(wintypes.FILETIME),
        ctypes.POINTER(wintypes.FILETIME),
        ctypes.POINTER(wintypes.FILETIME),
        ctypes.POINTER(wintypes.FILETIME),
    ]
    get_process_times.restype = wintypes.BOOL
    creation = wintypes.FILETIME()
    exit_time = wintypes.FILETIME()
    kernel = wintypes.FILETIME()
    user = wintypes.FILETIME()
    if not get_process_times(
        wintypes.HANDLE(int(handle)),
        ctypes.byref(creation),
        ctypes.byref(exit_time),
        ctypes.byref(kernel),
        ctypes.byref(user),
    ):
        return 0.0
    to_100ns = lambda ft: (ft.dwHighDateTime << 32) | ft.dwLowDateTime
    return (to_100ns(kernel) + to_100ns(user)) / 10_000_000.0


def child_cpu_seconds():
    if resource is not None:
        usage = resource.getrusage(resource.RUSAGE_CHILDREN)
        return usage.ru_utime + usage.ru_stime
    with _CHILD_CPU_LOCK:
        return _CHILD_CPU_SECONDS


def run_subprocess(command, *, cwd=None, env=None, stdout=None, stderr=None, text=None, timeout=None):
    kwargs = {'cwd': cwd, 'env': env, 'stdout': stdout, 'stderr': stderr, 'timeout': timeout}
    if text is not None:
        kwargs['text'] = text
    if resource is not None or sys.platform != 'win32' or subprocess.run is not _ORIGINAL_SUBPROCESS_RUN:
        return subprocess.run(command, **kwargs)
    with subprocess.Popen(command, cwd=cwd, env=env, stdout=stdout, stderr=stderr,
                          text=bool(text)) as process:
        try:
            out, err = process.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            process.kill()
            process.communicate()
            raise
        finally:
            _record_child_cpu_seconds(_windows_process_cpu_seconds(process._handle))
        return subprocess.CompletedProcess(command, process.returncode, out, err)


def _is_workspace_package_id(package_id):
    if package_id.startswith(f'path+file://{ROOT}/crates/'):
        return True
    if sys.platform == 'win32':
        return package_id.lower().startswith(f'path+{ROOT.as_uri().lower()}/crates/')
    return False


def _available_bytes(path):
    if hasattr(os, 'statvfs'):
        filesystem = os.statvfs(path)
        return filesystem.f_bavail * filesystem.f_frsize
    return shutil.disk_usage(path).free


def _allocated_bytes(path):
    stat_result = path.stat()
    if hasattr(stat_result, 'st_blocks'):
        return stat_result.st_blocks * 512
    return stat_result.st_size
Target = namedtuple('Target', 'package_id name kind cwd exclusive cases', defaults=[None])
TypedTarget = namedtuple(
    'TypedTarget',
    'package_id name kind cwd exclusive cases executable argv discovery_argv env_allowlist '
    'timeout resource_class cleanup_owner',
    defaults=[None, (), (), (), 600, 'light', 'runner'],
)
SERVICE_LIB_TARGET = 'open-compute-service.lib.open_compute_service'
STORAGE_LIB_TARGET = 'open-compute-storage.lib.open_compute_storage'
# These serial libraries outlast every other target; workspace runs split their ordinary
# cases by name hash so coverage shards can run the parts in parallel.
CASE_PARTS = {
    SERVICE_LIB_TARGET: (SERVICE_LIB_TARGET, 'service-library-part-2',
                         'service-library-part-3', 'service-library-part-4'),
    STORAGE_LIB_TARGET: (STORAGE_LIB_TARGET, 'storage-library-part-2'),
}
CASE_PART_OWNERS = {SERVICE_PROCESS_TARGET, *(name for parts in CASE_PARTS.values() for name in parts)}
# Only these targets have been audited for independent TempDir/SQLite/S3/port-0 state
# and bounded resource use. The service library's real-process subset remains an
# exclusive barrier instead of starving parallel version probes.
# p0_1 scans global executable staging, so it is an exclusive barrier.
# The current Workflow product target's 16 concurrent MiB results exhausted
# shared kernel socket buffers in a
# parallel measurement. Keep the workload intact and isolate its test process.
CARGO_TARGETS = {
    'daemon': ('open-compute-service', 'p0_1_gate', True),
    # W2 adds CPU condemnation plus a SIGSTOP/restart cycle; keep that real-process
    # pressure out of the independently parallelized version and parser probes.
    'workers': ('open-compute-service', 'p0_2_runtime_gate', True),
    'bindings': ('open-compute-service', 'p0_3_resource_binding_gate', False),
    'kv': ('open-compute-service', 'p0_4_kv_gate', False),
    # The concurrent upload/readback matrix loses its HTTP stream under
    # coverage when it contends with the service-library process.
    'r2': ('open-compute-service', 'p0_5_r2_gate', True),
    'd1': ('open-compute-service', 'p0_6_d1_gate', False),
    'durable-objects': ('open-compute-service', 'p0_7_durable_objects_gate', False),
    'alarms': ('open-compute-service', 'p0_8_scheduler_do_alarms_gate', False),
    'core-products': ('open-compute-service', 'p0_exit_gate', False),
    'capabilities': ('open-compute-service', 'p1_conformance', False),
    'isolation': ('open-compute-service', 'p1_security', False),
    'crash-recovery': ('open-compute-service', 'p1_crash_process', False),
    'snapshots': ('open-compute-service', 'p1_snapshot_restore', False),
    'scheduler': ('open-compute-service', 'p2_1_scheduler_hardening_gate', False),
    'queues': ('open-compute-service', 'p2_2_queue_producer_gate', False),
    'workflow-runtime': ('open-compute-service', 'workflow_runtime_gate', False),
    'workflow-recovery': ('open-compute-service', 'workflow_recovery_gate', False),
    'queue-workflow-recovery': ('open-compute-service', 'p2_exit_gate', False),
    'assets': ('open-compute-service', 'p3_assets_gate', False),
    'dashboard': ('open-compute-service', 'dashboard_gate', False),
    'services-rpc': ('open-compute-service', 'p3_services_hard', False),
    'services-product': ('open-compute-service', 'p3_services_product', False),
    'services-events': ('open-compute-service', 'p3_services_events', False),
    'services-recovery': ('open-compute-service', 'p3_services_recovery', False),
    'cache-images': ('open-compute-service', 'p3_cache_images_gate', False),
    # Coverage instrumentation makes this real-workerd/search/provider matrix
    # contend with other process-heavy Gates and produce spurious backend failures.
    'search': ('open-compute-service', 'p5_search_gate', True),
    'recorded': ('open-compute-service', 'recorded_contracts', True),
    'cf-resources': ('open-compute-service', 'p6_cf_resource_gate', False),
    'browser': ('open-compute-service', 'p22_browser_run', True),
    'containers': ('open-compute-service', 'p23_containers', True),
    'cloudflare-sdk': ('open-compute-service', 'cloudflare_sdk_gate', False),
    'cf-cli': ('open-compute-service', 'p20_cf_cli', False),
    # Python snapshots and several fresh daemon generations own one serial scenario.
    'python-main': ('open-compute-service', 'p21_python_main', True),
    'python-frameworks': ('open-compute-service', 'p21_python_frameworks', True),
    'python-services': ('open-compute-service', 'p21_python_services', True),
    'python-queues': ('open-compute-service', 'p21_python_queues', True),
    'python-durable-objects': ('open-compute-service', 'p21_python_durable_objects', True),
    'python-workflows': ('open-compute-service', 'p21_python_workflows', True),
    'python-runtime': ('open-compute-service', 'p21_python_runtime', True),
    # Finish independent work together before the remaining exclusive barriers.
    'workflow-product': ('open-compute-service', 'workflow_product_gate', True),
    'runtime': ('open-compute-runtime', 'supervisor', True),
    'single-binary': ('open-compute-service', 'single_binary', True),
}
TYPED_TARGETS = {
    'contract': (None, 'contract', False),
    'cf-diff': (None, 'cf-diff', True),
    'ai-provider-qualification': (None, 'ai-provider-qualification', True),
    's3-provider-qualification': (None, 's3-provider-qualification', True),
}
TARGETS = {**CARGO_TARGETS, **TYPED_TARGETS}
PRODUCT_SCENARIOS = [
    'assets', 'services-rpc', 'services-product', 'services-events',
    'services-recovery', 'cache-images', 'dashboard',
    'python-main', 'python-frameworks', 'python-services', 'python-queues',
    'python-durable-objects',
    'python-workflows',
    'python-runtime',
]
GROUPS = {
    'core': [
        'daemon', 'workers', 'bindings', 'kv', 'r2', 'd1', 'durable-objects', 'alarms',
        'core-products',
    ],
    'platform': [
        'capabilities', 'isolation', 'crash-recovery', 'snapshots',
    ],
    'scheduling': [
        'scheduler', 'queues', 'workflow-runtime', 'workflow-recovery', 'queue-workflow-recovery',
        'workflow-product',
    ],
    'services': [
        'services-rpc', 'services-product', 'services-events', 'services-recovery',
    ],
    'product-isolation': ['isolation', *PRODUCT_SCENARIOS],
    'product-recovery': [
        'crash-recovery', 'snapshots', 'queue-workflow-recovery', 'workflow-recovery',
        *PRODUCT_SCENARIOS,
    ],
    'hibernation': [
        'durable-objects', 'capabilities',
    ],
    'workflow': [
        'workflow-runtime', 'workflow-recovery', 'workflow-product',
    ],
    'all': [*CARGO_TARGETS, 'contract'],
    'search-qualification': [
        'search', 'ai-provider-qualification',
    ],
}
GROUPS['products'] = ['contract', 'recorded', *GROUPS['core'], *GROUPS['platform'],
                      *GROUPS['scheduling'], *PRODUCT_SCENARIOS]


# Balanced from releases 42355843101 and 42364385332 with --jobs 2: independent targets share
# two slots, then exclusive targets run one at a time.
COVERAGE_SHARDS = (
    (
        'cache-images',
        'd1',
        'kv',
        'open-compute-core.lib.open_compute_core',
        'open-compute-document-parser.lib.open_compute_document_parser',
        'open-compute-document-parser.test.ocr',
        'open-compute-service.test.ai_provider_contract',
        'open-compute-service.test.cli',
        'open-compute-service.test.i203_cross_script',
        'open-compute-service.test.msrv_audit',
        'open-compute-storage.lib.open_compute_storage',
        'python-durable-objects',
        'recorded',
        'scheduler',
        'service-library-part-3',
        'services-recovery',
        'workflow-recovery',
    ),
    (
        'containers',
        'open-compute-document-parser.test.corpus',
        'open-compute-service.test.i203_limits',
        'open-compute-service.test.p28_lazy_runtime',
        'python-queues',
        'r2',
        'search',
        'service-process-lifecycle',
    ),
    (
        'alarms',
        'cf-resources',
        'durable-objects',
        'isolation',
        'open-compute-images.lib.open_compute_images',
        'open-compute-p1-fuzz.bin.p1-fuzz',
        'open-compute-runtime.bin.open-compute-supervisor-fixture',
        'open-compute-service.lib.open_compute_service',
        'open-compute-service.test.i203_python_apps',
        'open-compute-service.test.p1_reliability',
        'queue-workflow-recovery',
        'queues',
        'runtime',
        'services-events',
        'services-rpc',
        'single-binary',
        'workers',
        'workflow-runtime',
    ),
    (
        'capabilities',
        'cf-cli',
        'daemon',
        'open-compute-artifacts.lib.open_compute_artifacts',
        'open-compute-service.bin.host-extension-test-provider',
        'open-compute-service.bin.ocd',
        'open-compute-service.test.i203_rust_wasm',
        'open-compute-vendor-schema.bin.open-compute-vendor-schema',
        'python-services',
        'python-workflows',
        'service-library-part-2',
        'storage-library-part-2',
    ),
    (
        'assets',
        'browser',
        'contract',
        'crash-recovery',
        'open-compute-host.lib.open_compute_host',
        'open-compute-win32-ipc.lib.open_compute_win32_ipc',
        'open-compute-search.lib.open_compute_search',
        'open-compute-service.test.p29_deploy_builds_templates',
        'open-compute-service.test.p5_snapshot_restore',
        'open-compute-workers.lib.open_compute_workers',
        'python-frameworks',
        'service-library-part-4',
    ),
    (
        'bindings',
        'cloudflare-sdk',
        'core-products',
        'dashboard',
        'open-compute-runtime.lib.open_compute_runtime',
        'open-compute-service.test.r8_3_d1_migration',
        'open-compute-service.test.r8_3_kv_assets_migration',
        'python-main',
        'python-runtime',
        'services-product',
        'snapshots',
        'workflow-product',
    ),
)


def coverage_shard(targets, value):
    """Fail closed when Cargo adds a target until its shard is assigned here."""
    assigned = [name for shard in COVERAGE_SHARDS for name in shard]
    if len(assigned) != len(set(assigned)) or set(assigned) != targets.keys():
        raise ValueError("coverage shard partition must equal the full workspace target inventory")
    count = len(COVERAGE_SHARDS)
    match = re.fullmatch(r"([1-9][0-9]*)/([1-9][0-9]*)", value)
    if not match or int(match[2]) != count or int(match[1]) > count:
        raise ValueError(f"--shard must be i/{count} with i between 1 and {count}")
    members = set(COVERAGE_SHARDS[int(match[1]) - 1])
    return {name: target for name, target in targets.items() if name in members}


def prevent_macos_sleep():
    """Keep a local real-process Gate out of macOS suspend/resume."""
    marker = os.environ.pop('OPEN_COMPUTE_CAFFEINATED', None)
    if sys.platform != 'darwin' or os.environ.get('GITHUB_ACTIONS') == 'true' or marker == '1':
        return
    environment = dict(os.environ, OPEN_COMPUTE_CAFFEINATED='1')
    os.execve(
        '/usr/bin/caffeinate',
        ['/usr/bin/caffeinate', '-is', sys.executable, str(Path(__file__).resolve()), *sys.argv[1:]],
        environment,
    )


def selection(names):
    selected = set()
    for name in names:
        if name not in TARGETS and name not in GROUPS:
            raise ValueError(f'unknown Gate target: {name}')
        selected.update(GROUPS.get(name, [name]))
    return [name for name in TARGETS if name in selected]


def validate_contract_case_mapping():
    """Every contract/member reference must resolve to one audited native runner case."""
    catalog = json.loads((ROOT / 'test/conformance/catalog.json').read_text())
    if not isinstance(catalog, dict):
        raise ValueError('invalid conformance catalog')
    contracts = catalog.get('contracts')
    if catalog.get('schemaVersion') != 1 or not isinstance(contracts, list) or not contracts:
        raise ValueError('invalid conformance catalog')
    registered = {f'{target}::{case}' for target in TARGETS
                  for case in ONCE.get(target, ()) + TIMING.get(target, ())}
    referenced = set()
    for contract in contracts:
        if not isinstance(contract, dict):
            raise ValueError('invalid conformance contract')
        for field in ('positiveCases', 'negativeCases'):
            cases = contract.get(field)
            if not isinstance(cases, list) or not all(isinstance(case, str) for case in cases):
                raise ValueError(f'invalid conformance contract {field}')
            referenced.update(cases)
    evidence = catalog.get('memberEvidence')
    if not isinstance(evidence, list):
        raise ValueError('invalid conformance member evidence')
    for item in evidence:
        if not isinstance(item, dict):
            raise ValueError('invalid conformance member evidence')
        cases = item.get('runtimeCases', [])
        if (not isinstance(cases, list)
                or not all(isinstance(case, str) and case for case in cases)
                or len(cases) != len(set(cases))):
            raise ValueError('invalid conformance member runtime evidence')
        referenced.update(cases)
    missing = referenced - registered
    if missing:
        raise ValueError(f'catalog references unregistered Gate cases: {sorted(missing)}')


def rounds_from_env():
    value = os.environ.get('OPEN_COMPUTE_GATE_ROUNDS', '1')
    if value not in ('1', '3'):
        raise ValueError('OPEN_COMPUTE_GATE_ROUNDS must be 1 or 3')
    return int(value)


def round_plan(targets, rounds):
    """A full first pass owns coverage; later fresh processes own timing samples."""
    result = [targets]
    timing = {name: target._replace(cases=tuple(sorted(target_timing(name))))
              for name, target in targets.items() if target_timing(name)}
    if rounds == 3 and timing:
        result.extend([timing, timing])
    return result


def plan_summary(plans):
    return [{'round': number, 'targets': {name: target.cases for name, target in targets.items()}}
            for number, targets in enumerate(plans, 1)]


def discovered_cases(log, kind='cargo-test'):
    """Parse native discovery without building or executing product behavior."""
    raw = Path(log).read_text()
    if kind != 'cargo-test' and kind not in ('lib', 'test', 'bin'):
        try:
            result = json.loads(next(line for line in reversed(raw.splitlines()) if line.strip()))
        except (StopIteration, json.JSONDecodeError) as error:
            raise ValueError(f'invalid typed target inventory: {log}') from error
        cases = result.get('cases') if isinstance(result, dict) else None
        if (not isinstance(result, dict) or result.get('schemaVersion') != 1
                or not isinstance(cases, list)
                or not cases or not all(isinstance(case, str) and case for case in cases)
                or len(cases) != len(set(cases))):
            raise ValueError(f'invalid typed target inventory: {log}')
        return tuple(sorted(cases))
    cases = re.findall(r'^([^\s]+): test$', raw, re.MULTILINE)
    summary = re.findall(r'^(\d+) tests?, (\d+) benchmarks?$', raw, re.MULTILINE)
    if (len(summary) != 1 or tuple(map(int, summary[0])) != (len(cases), 0)
            or len(cases) != len(set(cases))):
        raise ValueError(f'invalid or unsupported libtest inventory: {log}')
    return tuple(sorted(cases))


def verify_case_inventory(targets, prepared, workspace=False):
    """Do not turn a renamed, new, or filtered-out test into successful acceptance."""
    inventories = {
        item['target']: discovered_cases(item['log'], targets[item['target']].kind)
        for item in prepared
    }
    for name in targets.keys() & TARGETS.keys():
        expected = set(target_once(name)) | set(target_timing(name))
        actual = set(inventories[name])
        if expected != actual:
            raise ValueError(f'{name}: case registry mismatch; missing={sorted(expected - actual)}; '
                             f'unregistered={sorted(actual - expected)}')
    # A coverage shard may hold only some partitions; each is derived from the full inventory.
    for base, parts in CASE_PARTS.items() if workspace else ():
        exclusive = set(service_process_cases()) if base == SERVICE_LIB_TARGET else set()
        owners = [*parts, SERVICE_PROCESS_TARGET] if exclusive else parts
        present = [name for name in owners if name in targets]
        if not present:
            continue
        inventory = set(inventories[present[0]])
        if any(set(inventories[name]) != inventory for name in present):
            raise ValueError(f'{base}: case partitions discovered different inventories')
        if missing := exclusive - inventory:
            raise ValueError(f'{base}: exclusive cases are missing: {sorted(missing)}')
        partitions = {name: set() for name in parts}
        for case in inventory - exclusive:
            partitions[parts[hashlib.sha256(case.encode()).digest()[0] % len(parts)]].add(case)
        if not all(partitions.values()):
            raise ValueError(f'{base}: every case partition must contain cases')
        partitions[SERVICE_PROCESS_TARGET] = exclusive
        for name in present:
            inventories[name] = tuple(sorted(partitions[name]))
    return {name: target._replace(cases=inventories[name]) for name, target in targets.items()}


def resolve_targets(selected, workspace):
    """Use Cargo's workspace inventory; unaudited targets remain exclusive."""
    metadata = json.loads(subprocess.check_output(
        ['cargo', 'metadata', '--locked', '--offline',
         '--no-deps', '--format-version=1'], cwd=ROOT, text=True))
    known = {(package, name): (label, exclusive)
             for label, (package, name, exclusive) in CARGO_TARGETS.items()}
    independent = {
        ('open-compute-core', 'lib'), ('open-compute-storage', 'lib'),
        ('open-compute-artifacts', 'lib'), ('open-compute-workers', 'lib'),
        ('open-compute-service', 'msrv_audit'),
        ('open-compute-service', 'p1_reliability'),
    }
    found = {}
    for package in metadata['packages']:
        if package['id'] not in metadata['workspace_members']:
            continue
        for target in package['targets']:
            if not target['test'] or target['kind'] == ['custom-build']:
                continue
            kind = target['kind'][0]
            label, exclusive = known.get((package['name'], target['name']), (
                f'{package["name"]}.{kind}.{target["name"]}',
                (package['name'], kind if kind == 'lib' else target['name']) not in independent))
            if workspace or label in selected:
                resolved = Target(
                    package['id'], target['name'], kind,
                    str(Path(package['manifest_path']).parent), exclusive,
                    tuple(sorted(target_once(label) + target_timing(label)))
                    if label in CARGO_TARGETS else None,
                )
                if workspace and label in CASE_PARTS:
                    # Only the service library's real-process cases need the exclusive barrier.
                    for part in CASE_PARTS[label]:
                        found[part] = resolved._replace(exclusive=False)
                    if label == SERVICE_LIB_TARGET:
                        found[SERVICE_PROCESS_TARGET] = resolved._replace(exclusive=True)
                else:
                    found[label] = resolved
    typed = {}
    if workspace or set(TYPED_TARGETS) & set(selected):
        bun = None
        if workspace or {'contract', 'cf-diff', 'ai-provider-qualification'} & set(selected):
            bun = shutil.which('bun')
            if bun is None:
                raise ValueError('bun is required for typed conformance targets')
        if workspace or 'contract' in selected:
            typed['contract'] = TypedTarget(
                None,
                'contract',
                'bun-test',
                str(ROOT),
                False,
                tuple(sorted(ONCE['contract'] + TIMING.get('contract', ()))),
                bun,
                (str(ROOT / 'test/conformance/check.ts'),),
                ('--list',),
                ('PATH', 'HOME'),
                120,
                'light',
                'conformance-check',
            )
        if 'cf-diff' in selected:
            typed['cf-diff'] = TypedTarget(
                None,
                'cf-diff',
                'cloudflare-differential',
                str(ROOT),
                True,
                tuple(sorted(ONCE['cf-diff'] + TIMING.get('cf-diff', ()))),
                bun,
                (str(ROOT / 'test/conformance/differential.ts'),),
                ('--list',),
                (
                    'PATH', 'HOME', 'OPEN_COMPUTE_CF_MUTATION_ACK',
                    'OPEN_COMPUTE_CF_ACCOUNT_ID', 'OPEN_COMPUTE_CF_ACCOUNT_ALIAS',
                    'OPEN_COMPUTE_CF_CLI', 'CLOUDFLARE_API_TOKEN',
                    'OPEN_COMPUTE_ENDPOINT', 'OPEN_COMPUTE_PUBLIC_ENDPOINT', 'OPEN_COMPUTE_ACCOUNT_ID',
                    'OPEN_COMPUTE_ADMIN_TOKEN',
                ),
                1800,
                'external-exclusive',
                'differential-runner',
            )
        if 'ai-provider-qualification' in selected:
            typed['ai-provider-qualification'] = TypedTarget(
                None,
                'ai-provider-qualification',
                'bun-test',
                str(ROOT),
                True,
                tuple(sorted(ONCE['ai-provider-qualification'])),
                bun,
                (str(ROOT / 'test/conformance/ai-provider-qualification.ts'),),
                ('--list',),
                (
                    'PATH', 'HOME', 'RUSTFLAGS', 'CARGO_HOME', 'RUSTUP_HOME',
                    'CARGO_INCREMENTAL',
                    'OPEN_COMPUTE_TEST_WORKERD',
                    'OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE', 'OPEN_COMPUTE_BUILD_CADDY',
                    'BAILIAN_API_HOST', 'BAILIAN_API_KEY', 'DEEPSEEK_API_KEY',
                    'COHERE_API_KEY',
                ),
                1800,
                'external-exclusive',
                'ai-provider-qualification',
            )
        if 's3-provider-qualification' in selected:
            shell = shutil.which('sh')
            if shell is None:
                raise ValueError('sh is required for the S3 provider qualification')
            typed['s3-provider-qualification'] = TypedTarget(
                None,
                's3-provider-qualification',
                's3-provider-qualification',
                str(ROOT),
                True,
                tuple(sorted(ONCE['s3-provider-qualification'])),
                shell,
                (str(ROOT / 'test/s3-provider-qualification.sh'),),
                ('--list',),
                (
                    'PATH', 'HOME', 'RUSTFLAGS', 'CARGO_HOME', 'RUSTUP_HOME',
                    'CARGO_INCREMENTAL',
                    'OPEN_COMPUTE_TEST_R2_S3_ENDPOINT',
                    'OPEN_COMPUTE_TEST_R2_S3_REGION',
                    'OPEN_COMPUTE_TEST_R2_S3_BUCKET',
                    'OPEN_COMPUTE_TEST_R2_S3_ACCESS_KEY_ID',
                    'OPEN_COMPUTE_TEST_R2_S3_SECRET_ACCESS_KEY',
                    'OPEN_COMPUTE_TEST_R2_S3_MUTATION_ACK',
                ),
                1200,
                'external-exclusive',
                's3-provider-qualification',
            )
    if workspace:
        missing = CARGO_TARGETS.keys() - found.keys()
        if missing:
            raise ValueError(f'Cargo workspace is missing registered Gate targets: {sorted(missing)}')
        # CLI first loads the actual ocd executable before timed runtime probes.
        # Runtime's tight process-fault windows require an exclusive slot even though
        # its hooks/staging are private; the other libraries have passed together.
        # Prove the packaged single binary before the long parallel section, then
        # complete independent jobs together; other global-state jobs are barriers.
        resolved = dict(sorted(found.items(), key=lambda item: (
            0 if item[0] == 'open-compute-service.test.cli' else
            1 if item[0] == 'single-binary' else
            2 if item[0] == 'search' else 4 if item[1].exclusive else 3,
            item[0])))
        resolved.update(typed)
        return resolved
    found.update(typed)
    missing = set(selected) - found.keys()
    if missing:
        raise ValueError(f'Cargo metadata is missing selected targets: {sorted(missing)}')
    return {name: found[name] for name in selected}


def digest(path):
    with path.open('rb') as file:
        return hashlib.file_digest(file, 'sha256').hexdigest()


def source_identity_excluded(name):
    return '__pycache__' in Path(os.fsdecode(name)).parts


def source_identity():
    names = subprocess.check_output(
        ['git', '-c', 'core.excludesFile=/dev/null', 'ls-files', '-z', '--cached'], cwd=ROOT,
    ).split(b'\0')
    result = hashlib.sha256()
    for name in sorted(set(names) - {b''}):
        if source_identity_excluded(name):
            continue
        # Designs/history are not runtime inputs. Maintained references include
        # embedded runbooks and conformance fixtures, so include them in the report identity.
        if name.startswith(b'docs/') and not name.startswith(b'docs/references/'):
            continue
        path = ROOT / os.fsdecode(name)
        result.update(name + b'\0')
        result.update(digest(path).encode() if path.is_file() else b'deleted')
    return result.hexdigest()


def verify_inputs(*, probe_version=True):
    lock_path = ROOT / 'packages/runtime/workerd.lock.json'
    pin = json.loads(lock_path.read_text())
    arch = {'aarch64': 'arm64', 'arm64': 'arm64', 'x86_64': 'x64', 'AMD64': 'x64'}.get(platform.machine())
    os_name = 'windows' if sys.platform == 'win32' else sys.platform
    target = f'{os_name}-{arch}'
    entry = pin['targets'].get(target)
    if entry is None:
        raise ValueError(f'formal pin does not support {target}')
    result = {'target': target, 'pin_sha256': digest(lock_path), 'workerd': pin['release']}
    for variable, field in [('OPEN_COMPUTE_TEST_WORKERD', 'binarySha256'),
                            ('OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE', 'archiveSha256')]:
        configured = os.environ.get(variable)
        if variable == 'OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE' and configured is None:
            path = ROOT / '.temp/workerd-build' / target / entry[field] / entry['archiveName']
        else:
            path = Path(configured or '')
        if not path.is_absolute() or path.is_symlink() or not path.is_file():
            raise ValueError(f'{variable} must name an existing absolute regular file; no downloads')
        if digest(path) != entry[field]:
            raise ValueError(f'{variable} SHA-256 does not match the formal pin')
        result[field] = entry[field]
    if probe_version:
        version = subprocess.run([os.environ['OPEN_COMPUTE_TEST_WORKERD'], '--version'],
                                 capture_output=True, text=True, check=True, timeout=20)
        if version.stdout.strip() != pin['expectedVersionOutput']:
            raise ValueError('workerd version does not match the formal pin')
    manifest = ROOT / 'packages/runtime/dist/manifest.json'
    if not manifest.is_file():
        raise ValueError('runtime assets missing; run bun run build explicitly before the Gate')
    result['manifest_sha256'] = digest(manifest)
    return result



def container_inputs_identity():
    """Freeze the explicit P23 OCI graphs, declared Broker contract and built Worker bytes."""
    configured = os.environ.get('OPEN_COMPUTE_TEST_CONTAINERS_INPUT')
    if not configured:
        raise ValueError('containers requires OPEN_COMPUTE_TEST_CONTAINERS_INPUT')
    path = Path(configured)
    if not path.is_absolute() or path.is_symlink() or not path.is_file() or path.stat().st_size > 65536:
        raise ValueError('P23 input JSON must be an absolute bounded regular file')
    value = json.loads(path.read_text())
    if not isinstance(value, dict) or set(value) != {'containers', 'images'}:
        raise ValueError('P23 input JSON has an invalid closed schema')
    provider = value['containers']
    if not isinstance(provider, dict) or set(provider) != {
            'broker_socket', 'provider_contract_sha256', 'max_instances',
            'max_snapshots', 'max_snapshot_bytes', 'resources'}:
        raise ValueError('P23 Broker configuration has an invalid closed schema')
    if (type(provider['max_snapshots']) is not int
            or not 1 <= provider['max_snapshots'] <= 100_000
            or type(provider['max_snapshot_bytes']) is not int
            or not 1 <= provider['max_snapshot_bytes'] <= (1 << 63) - 1):
        raise ValueError('P23 snapshot retention limits are invalid')
    contract = provider['provider_contract_sha256']
    if not isinstance(contract, str) or not re.fullmatch('[0-9a-f]{64}', contract):
        raise ValueError('P23 Broker contract digest is invalid')
    images = value['images']
    if not isinstance(images, list) or len(images) != 2:
        raise ValueError('P23 requires exactly two prepared OCI graphs')
    files = []
    def record_file(name, maximum):
        if not isinstance(name, str):
            raise ValueError('P23 OCI paths must be strings')
        file = Path(name)
        if not file.is_absolute() or file.is_symlink() or not file.is_file() or file.stat().st_size > maximum:
            raise ValueError('P23 OCI input must be an absolute bounded regular file')
        sha = digest(file)
        files.append({'sha256': sha, 'size': file.stat().st_size})
        return sha
    for image in images:
        if not isinstance(image, dict) or set(image) != {'manifest', 'blobs'}:
            raise ValueError('P23 OCI image has an invalid closed schema')
        graph_start = len(files)
        record_file(image['manifest'], 1 << 20)
        blobs = image['blobs']
        if not isinstance(blobs, list) or not 1 <= len(blobs) <= 129:
            raise ValueError('P23 OCI blob inventory is invalid')
        for blob in blobs:
            if not isinstance(blob, dict) or set(blob) != {'path', 'sha256'}:
                raise ValueError('P23 OCI blob has an invalid closed schema')
            if record_file(blob['path'], 1 << 30) != blob['sha256']:
                raise ValueError('P23 OCI blob digest mismatch')
        if sum(file['size'] for file in files[graph_start:]) > 1 << 30:
            raise ValueError('P23 OCI graph exceeds the explicit 1 GiB budget')
    bundle = ROOT / 'test/applications/containers/.cloudflare/output/v1/workers/default/bundle'
    if not (bundle / 'index.js').is_file():
        raise ValueError('P23 ordinary SDK Worker must be explicitly built')
    built = []
    for file in sorted(bundle.rglob('*')):
        if file.is_symlink():
            raise ValueError('P23 Worker bundle may not contain symlinks')
        if file.is_file() and file.suffix != '.map' and '.vite' not in file.relative_to(bundle).parts:
            if file.suffix not in {'.js', '.wasm'} or file.stat().st_size > 16 << 20:
                raise ValueError('P23 Worker bundle contains an invalid module')
            built.append({'module': str(file.relative_to(bundle)), 'sha256': digest(file)})
    output = bundle.parents[2]
    configurations = [bundle.parent / 'worker.config.json',
                      *sorted((output / 'containers').glob('*/container.config.json'))]
    if len(configurations) < 2:
        raise ValueError('P23 Build Output requires Worker and Container configuration')
    metadata = []
    for file in configurations:
        if file.is_symlink() or not file.is_file() or file.stat().st_size > 1 << 20:
            raise ValueError('P23 Build Output configuration must be a bounded regular file')
        metadata.append({'path': str(file.relative_to(output)), 'sha256': digest(file)})
    return {'input_sha256': digest(path), 'provider_contract_sha256': contract,
            'oci_files': files, 'worker_modules': built, 'build_configurations': metadata}


def verify_selected_inputs(targets, *, probe_version=True):
    """L0 typed checks need only frozen manifests; Cargo product Gates need runtime inputs."""
    if sys.platform != 'win32' and 'daemon' in targets and not (shutil.which('/usr/sbin/lsof') or shutil.which('lsof')):
        raise ValueError('daemon requires lsof; install the process Gate tool before running')
    if (any(not isinstance(target, TypedTarget) for target in targets.values())
            or 'ai-provider-qualification' in targets):
        result = verify_inputs(probe_version=probe_version)
        if 'containers' in targets:
            result['containers'] = container_inputs_identity()
        return result
    return {
        'baseline_sha256': digest(ROOT / 'test/conformance/baseline.json'),
        'catalog_sha256': digest(ROOT / 'test/conformance/catalog.json'),
        'capabilities_sha256': digest(ROOT / 'share/cloudflare-capabilities.json'),
    }


def build_targets(targets, directory, workspace, *, coverage_targets=None):
    cargo_targets = {name: target for name, target in targets.items()
                     if not isinstance(target, TypedTarget)}
    artifacts = {name: target.executable for name, target in targets.items()
                 if isinstance(target, TypedTarget)}
    typed_inputs = {
        name: {
            'kind': target.kind,
            'executable': digest(Path(target.executable)),
            'argv': list(target.argv),
            'source_sha256': digest(Path(target.argv[0])),
            'env_allowlist': list(target.env_allowlist),
            'timeout': target.timeout,
            'resource_class': target.resource_class,
            'cleanup_owner': target.cleanup_owner,
        }
        for name, target in targets.items() if isinstance(target, TypedTarget)
    }
    if not cargo_targets:
        return artifacts, {'invocations': 0, 'seconds': 0.0, 'executables': {},
                           'typed_targets': typed_inputs}
    expected = {}
    for name, target in cargo_targets.items():
        key = (target.package_id, target.name, target.kind)
        expected.setdefault(key, []).append(name)
    for names in expected.values():
        if len(names) > 1 and not set(names) <= CASE_PART_OWNERS:
            raise RuntimeError(f'Cargo test executable has duplicate Gate owners: {sorted(names)}')
    command = ['cargo', 'test', '--locked', '--offline',
               '--all-features', '--no-run', '--message-format=json']
    if workspace:
        command += ['--workspace', '--all-targets']
    else:
        for package in dict.fromkeys(target.package_id for target in cargo_targets.values()):
            command += ['-p', package]
        for target in dict.fromkeys(target.name for target in cargo_targets.values()):
            command += ['--test', target]
    start = time.monotonic()
    with (directory / 'build.stderr.log').open('x') as errors:
        result = run_subprocess(command, cwd=ROOT, stdout=subprocess.PIPE, stderr=errors, text=True)
    coverage_executables = []
    with (directory / 'build.jsonl').open('x') as output:
        output.write(result.stdout)
    if result.returncode:
        errors_path = directory / 'build.stderr.log'
        sys.stderr.write(errors_path.read_text(errors='replace'))
        raise RuntimeError(f'build failed; see {errors_path}')
    for line in result.stdout.splitlines():
        item = json.loads(line)
        if (item.get('reason') == 'compiler-artifact' and item.get('executable')
                and _is_workspace_package_id(item.get('package_id', ''))):
            coverage_executables.append(Path(item['executable']))
        if item.get('reason') == 'compiler-artifact' and item.get('executable') and item['profile']['test']:
            # `cargo test --all-targets` still emits ordinary binaries in the test
            # profile even when their Cargo target explicitly has `test = false`.
            # They are build inputs, not libtest harnesses and have no case inventory.
            if item['target'].get('test') is False:
                continue
            key = (item['package_id'], item['target']['name'], item['target']['kind'][0])
            if key not in expected:
                raise RuntimeError(f'Cargo produced an unplanned test executable: {key}')
            for name in expected[key]:
                artifacts[name] = item['executable']
    missing = cargo_targets.keys() - artifacts.keys()
    if missing:
        raise RuntimeError(f'Cargo did not produce selected Gate executables: {missing}')
    if os.environ.get('CARGO_LLVM_COV'):
        run_dir = Path(os.environ.get('OPEN_COMPUTE_COVERAGE_RUN_DIR', str(directory)))
        if not run_dir.is_absolute() or run_dir.is_symlink() or not run_dir.is_dir():
            raise RuntimeError(f'coverage run path is not an owned directory: {run_dir}')
        object_dir = run_dir / 'objects'
        # Every run owns a fresh object set. Never unlink retained earlier evidence.
        if object_dir.exists() or object_dir.is_symlink():
            raise RuntimeError(f'refusing to overwrite coverage objects: {object_dir}')
        object_dir.mkdir(mode=0o700)
        executables = sorted(set(coverage_executables))
        if coverage_targets is not None:
            # Retain this shard's tests and shared child binaries, so merge does not need every full workspace.
            all_tests = {Path(artifacts[name]) for name in cargo_targets}
            selected_tests = {Path(artifacts[name]) for name in cargo_targets if name in coverage_targets}
            executables = [path for path in executables if path not in all_tests or path in selected_tests]
        print(f'Preserving {len(executables)} coverage objects: '
              f'{sum(path.stat().st_size for path in executables)} bytes', flush=True)
        for index, executable in enumerate(executables):
            destination = object_dir / f'{index:03d}-{executable.name}'
            print(f'Coverage object {index + 1}/{len(executables)}: '
                  f'bytes={executable.stat().st_size} '
                  f'available={_available_bytes(object_dir)}', flush=True)
            # Filesystem clones preserve bytes when Cargo replaces its cache
            # without allocating another full object set for each run.
            if sys.platform == 'linux':
                # GNU cp already copies bytes when this filesystem cannot clone.
                subprocess.check_call(['cp', '--reflink=auto', '--preserve=mode,timestamps',
                                       str(executable), str(destination)])
            elif sys.platform == 'darwin':
                try:
                    subprocess.check_call(['/bin/cp', '-c', '-p', str(executable), str(destination)],
                                          stderr=subprocess.DEVNULL)
                except (OSError, subprocess.CalledProcessError):
                    shutil.copy2(executable, destination)
            else:
                shutil.copy2(executable, destination)
            print(f'Preserved coverage object {index + 1}/{len(executables)}: '
                  f'allocated={_allocated_bytes(destination)} '
                  f'available={_available_bytes(object_dir)}', flush=True)
        if hasattr(os, 'statvfs'):
            filesystem = os.statvfs(ROOT)
            print('Coverage filesystem (blocks, free, available, block bytes): '
                  f'{filesystem.f_blocks}, {filesystem.f_bfree}, '
                  f'{filesystem.f_bavail}, {filesystem.f_frsize}', flush=True)
        else:
            usage = shutil.disk_usage(ROOT)
            print('Coverage filesystem (total, used, free bytes): '
                  f'{usage.total}, {usage.used}, {usage.free}', flush=True)
    return artifacts, {'invocations': 1, 'seconds': time.monotonic() - start,
                       'executables': {name: digest(Path(artifacts[name])) for name in cargo_targets},
                       'typed_targets': typed_inputs}


def ci_progress(name, phase, status, seconds=None):
    """Expose only runner-owned target state while retaining private process logs locally."""
    if os.environ.get('GITHUB_ACTIONS') == 'true':
        with CI_PROGRESS_LOCK:
            print('CI_GATE_PROGRESS ' + json.dumps({
                'target': name, 'phase': phase, 'status': status, 'seconds': seconds,
            }), flush=True)


def execute_target(name, executable, directory, target, *, list_only=False):
    directory.mkdir()
    # Supervisor fixtures inherit a cleared environment from the production spawn
    # path. Keep their relative diagnostic output (including LLVM profiles) in this
    # run, without passing test variables through that security boundary.
    cwd = str(directory.resolve()) if name == 'runtime' else target.cwd
    # Keep pathname-based Unix sockets below SUN_LEN even with long target labels.
    # Retained evidence is moved beside the log only after the process has exited.
    # Respect TMPDIR so local-storage tests do not inherit a shared repository filesystem.
    temporary = Path(tempfile.mkdtemp(prefix='oc-gate-')).resolve()
    if isinstance(target, TypedTarget):
        env = {key: os.environ[key] for key in target.env_allowlist if key in os.environ}
        if sys.platform == 'win32':
            for key in ('SYSTEMROOT', 'WINDIR', 'COMSPEC', 'PATHEXT',
                        'TEMP', 'TMP', 'USERPROFILE', 'LOCALAPPDATA'):
                if key in os.environ:
                    env[key] = os.environ[key]
        env.update(TMPDIR=str(temporary), TMP=str(temporary), TEMP=str(temporary))
    else:
        env = dict(os.environ, TMPDIR=str(temporary), TMP=str(temporary), TEMP=str(temporary))
    # Native tests also spawn cf/Bun. Their compile caches must not leak into TMPDIR.
    env['BUN_RUNTIME_TRANSPILER_CACHE_PATH'] = '0'
    env['NODE_DISABLE_COMPILE_CACHE'] = '1'
    if name == 'search':
        env.setdefault('OPEN_COMPUTE_TEST_EMBEDDING_API_KEY', 'fixture-secret')
    # Repetition belongs only to this runner, including when a test spawns its own fixture.
    env.pop('OPEN_COMPUTE_GATE_ROUNDS', None)
    start = time.monotonic()
    retained_temporary = None
    try:
        # JSON targets own stdout; compiler diagnostics must not become protocol data.
        with (directory / 'output.log').open('x') as output, \
             ((directory / 'stderr.log').open('x') if isinstance(target, TypedTarget)
              else nullcontext(subprocess.STDOUT)) as errors:
            # Native harness loading can trigger slow host executable assessment. Finish
            # discovery before any product timeout starts; never prewarm product state.
            if isinstance(target, TypedTarget):
                arguments = [*target.argv, *(target.discovery_argv if list_only else ())]
                if not list_only:
                    arguments += [item for case in target.cases or () for item in ('--case', case)]
            else:
                arguments = ['--list'] if list_only else ['--test-threads=1', '--nocapture']
                if not list_only and target.cases:
                    arguments += ['--exact', *target.cases]
            ci_progress(name, 'prepare' if list_only else 'test', 'START')
            process = run_subprocess([executable, *arguments], cwd=cwd, env=env,
                                     stdout=output, stderr=errors,
                                     timeout=600 if list_only else target.timeout
                                     if isinstance(target, TypedTarget) else None)
    finally:
        leftovers = any(temporary.iterdir())
        if leftovers:
            destination = directory / 'tmp'
            if destination.exists() or destination.is_symlink():
                raise RuntimeError(f'refusing to overwrite retained evidence: {destination}')
            try:
                temporary.rename(destination)
            except OSError as error:
                if error.errno != errno.EXDEV and getattr(error, 'winerror', None) != 17:
                    raise
                # Keep original failure metadata on its filesystem; copy only for the report.
                shutil.copytree(_win_long_path(temporary), _win_long_path(destination), symlinks=True)
                retained_temporary = str(temporary)
        else:
            temporary.rmdir()
    result = {'target': name, 'exit_code': process.returncode,
              'seconds': time.monotonic() - start, 'log': str(directory / 'output.log'),
              'cwd': cwd}
    if retained_temporary is not None:
        result['retained_temporary'] = retained_temporary
    if process.returncode == 0 and leftovers:
        result['exit_code'] = 1
        result['error'] = 'test left temporary files behind; retained beside its output log'
    # Do not print process output: tests can deliberately emit canaries on failure.
    raw = (directory / 'output.log').read_bytes()
    if (not list_only and process.returncode == 0 and target.cases is not None
            and isinstance(target, TypedTarget)):
        try:
            typed = json.loads(next(line for line in reversed(raw.decode().splitlines()) if line.strip()))
        except (StopIteration, UnicodeDecodeError, json.JSONDecodeError):
            typed = None
        cases = typed.get('cases') if isinstance(typed, dict) else None
        passed = [item.get('id') for item in cases or []
                  if isinstance(item, dict) and item.get('status') == 'passed']
        failed = [item.get('id') for item in cases or []
                  if isinstance(item, dict) and item.get('status') != 'passed']
        if (typed is None or typed.get('schemaVersion') != 1 or typed.get('status') != 'passed'
                or failed or tuple(sorted(passed)) != tuple(sorted(target.cases))):
            result['exit_code'] = 1
            result['error'] = 'typed target did not pass every planned case exactly once'
        else:
            result['cases_passed'] = len(passed)
            if target.kind == 'cloudflare-differential':
                differential = typed.get('differential')
                if not isinstance(differential, dict):
                    result['exit_code'] = 1
                    result['error'] = 'differential target omitted its sanitized result and cleanup report'
                else:
                    diff_path = directory / 'diff-report.json'
                    diff_path.write_text(json.dumps({
                        'schemaVersion': 1,
                        'status': typed['status'],
                        **differential,
                    }, indent=2) + '\n')
                    result['diff_report'] = str(diff_path)
        result['cases'] = target.cases
    elif not list_only and process.returncode == 0 and target.cases is not None:
        summary = re.findall(
            rb'^test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored; '
            rb'(\d+) measured; (\d+) filtered out;', raw, re.MULTILINE)
        if not summary or tuple(map(int, summary[-1][:4])) != (len(target.cases), 0, 0, 0):
            result['exit_code'] = 1
            result['error'] = 'libtest did not pass every planned case, or ignored/measured cases were present'
        else:
            result['cases_passed'] = int(summary[-1][0])
        result['cases'] = target.cases
    if process.returncode == 0 and any(canary in raw for canary in [
        b'AKIAEXAMPLEKEYID01', b'wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY',
        b'OPEN_COMPUTE_TEST_WORKERD_TOKEN', b'x-open-compute-generation-token',
    ]):
        result['exit_code'] = 1
        result['error'] = 'process output contains a secret canary; inspect retained evidence locally'
    phase = 'prepare ' if list_only else ''
    with CI_PROGRESS_LOCK:
        print(f'{phase}{name}: {"PASS" if result["exit_code"] == 0 else "FAIL"} {result["seconds"]:.2f}s', flush=True)
        ci_progress(name, phase.strip() or 'test',
                    'PASS' if result['exit_code'] == 0 else 'FAIL', round(result['seconds'], 2))
    return result


def run_round(targets, artifacts, directory, jobs, execute=execute_target, *, keep_going=False):
    """Run selected targets once, preserving exclusive barriers and the failure policy."""
    directory.mkdir()
    results = []
    pending = iter(targets)
    waiting = next(pending, None)
    running = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as pool:
        failed = False
        while waiting is not None or running:
            while (not failed or keep_going) and waiting is not None and len(running) < jobs:
                exclusive = targets[waiting].exclusive
                if running and (exclusive or any(targets[name].exclusive for name in running.values())):
                    break
                name = waiting
                future = pool.submit(execute, name, artifacts[name], directory / name, targets[name])
                running[future] = name
                waiting = next(pending, None)
                if exclusive:
                    break
            if not running:
                break
            done, _ = concurrent.futures.wait(running, return_when=concurrent.futures.FIRST_COMPLETED)
            for future in done:
                name = running.pop(future)
                try:
                    result = future.result()
                except Exception as error:
                    result = {'target': name, 'exit_code': 1, 'error': str(error)}
                results.append(result)
                failed |= result['exit_code'] != 0
            if failed and not keep_going:
                waiting = None
    return results


def write_contract_report(directory, report):
    """Project native Gate results onto the frozen catalog without inflating pass counts."""
    baseline_path = ROOT / 'test/conformance/baseline.json'
    catalog_path = ROOT / 'test/conformance/catalog.json'
    catalog = json.loads(catalog_path.read_text())
    passed = set()
    failed_targets = set()
    executed = set()
    differential_reports = []
    for round_result in report.get('results', []):
        for result in round_result.get('targets', []):
            target = result.get('target')
            if not isinstance(target, str):
                continue
            cases = result.get('cases', ())
            if isinstance(cases, (list, tuple)):
                ids = {f'{target}::{case}' for case in cases if isinstance(case, str)}
                executed.update(ids)
                if result.get('exit_code') == 0:
                    passed.update(ids)
                else:
                    failed_targets.add(target)
            elif result.get('exit_code') != 0:
                failed_targets.add(target)
            if isinstance(result.get('diff_report'), str):
                differential_reports.append(result['diff_report'])
    contracts = []
    counts = {'passed': 0, 'failed': 0, 'not_run': 0, 'unsupported': 0, 'blocked': 0}
    for contract in catalog['contracts']:
        evidence = list(dict.fromkeys(contract['positiveCases'] + contract['negativeCases']))
        if contract['status'] == 'blocked':
            outcome = 'blocked'
        elif contract['status'] == 'unsupported':
            outcome = 'unsupported'
        elif evidence and all(case in passed for case in evidence):
            outcome = 'passed'
        elif any(case.split('::', 1)[0] in failed_targets for case in evidence):
            outcome = 'failed'
        else:
            outcome = 'not_run'
        counts[outcome] += 1
        contracts.append({
            'id': contract['id'],
            'product': contract['product'],
            'status': contract['status'],
            'outcome': outcome,
            'cases': [{'id': case, 'result': 'passed' if case in passed else
                       'executed_failed' if case in executed else 'not_run'} for case in evidence],
            'rejectionEvidence': ('passed' if contract['status'] != 'unsupported'
                                  or evidence and all(case in passed for case in evidence)
                                  else 'failed' if any(case.split('::', 1)[0] in failed_targets
                                                       for case in evidence) else 'not_run'),
            'deviations': contract['deviations'],
        })
    unsupported_complete = all(
        item['status'] != 'unsupported' or item['rejectionEvidence'] == 'passed'
        for item in contracts
    )
    supported_complete = (counts['failed'] == 0 and counts['not_run'] == 0
                          and counts['blocked'] == 0 and unsupported_complete)
    unsupported_failed = any(
        item['status'] == 'unsupported' and item['rejectionEvidence'] == 'failed'
        for item in contracts
    )
    local_verdict = ('contract_go' if supported_complete else
                     'no_go' if counts['failed'] or counts['blocked'] or unsupported_failed
                     else 'incomplete')
    differential = 'not_qualified'
    if differential_reports:
        if len(set(differential_reports)) != 1:
            raise ValueError('more than one differential report was produced')
        diff = json.loads(Path(differential_reports[0]).read_text())
        differential = 'qualified' if diff.get('status') == 'passed' else 'failed'
    platform_verdict = ('go' if local_verdict == 'contract_go' and differential == 'qualified'
                        else 'conditional_go' if local_verdict == 'contract_go'
                        and differential == 'not_qualified' else 'no_go'
                        if local_verdict == 'no_go' or differential == 'failed' else 'incomplete')
    result = {
        'schemaVersion': 1,
        'baselineSha256': digest(baseline_path),
        'catalogSha256': digest(catalog_path),
        'sourceSha256': report.get('source_sha256'),
        'localVerdict': local_verdict,
        'cloudflareDifferential': differential,
        'platformVerdict': platform_verdict,
        'counts': counts,
        'contracts': contracts,
    }
    path = directory / 'contract-report.json'
    path.write_text(json.dumps(result, indent=2) + '\n')
    report['contract_report'] = str(path)
    report['contract_verdict'] = result['platformVerdict']


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('targets', nargs='*', help='Gate targets/groups; use --list to inspect the plan')
    parser.add_argument('--workspace', action='store_true',
                        help='all Cargo test executables; diagnostic rounds repeat only product timing cases')
    parser.add_argument('--shard', help='workspace coverage partition i/N (all targets must be assigned)')
    parser.add_argument('--jobs', type=int, default=DEFAULT_JOBS,
                        help='audited independent processes (default: min(4, CPU count))')
    parser.add_argument('--list', action='store_true', help='validate and print the exact plan without building or running')
    parser.add_argument('--keep-going', action='store_true',
                        help='collect failures from every selected target once; never retry')
    parser.add_argument('--refresh', action='store_true',
                        help='refresh portable recordings after successful live cf-diff')
    args = parser.parse_args()
    if args.shard and not args.workspace:
        raise ValueError('--shard requires --workspace')
    rounds = rounds_from_env()
    validate_registry(TARGETS)
    validate_contract_case_mapping()
    if args.workspace and args.targets:
        raise ValueError('--workspace cannot be combined with Gate targets')
    flags = ' '.join(os.environ.get(name, '') for name in [
        'RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS', '__CARGO_LLVM_COV_RUSTC_WRAPPER_RUSTFLAGS'])
    coverage = bool(os.environ.get('CARGO_LLVM_COV') or 'instrument-coverage' in flags)
    if rounds == 3 and (os.environ.get('CARGO_LLVM_COV') or 'instrument-coverage' in flags):
        raise ValueError('diagnostic timing rounds require uninstrumented executables; coverage runs once')
    if not args.workspace and not args.targets:
        raise ValueError('select Gate targets or --workspace')
    if not 1 <= args.jobs <= (os.cpu_count() or 1):
        raise ValueError('--jobs must be between 1 and the host CPU count')
    selected = selection(args.targets)
    if args.refresh and (args.workspace or selected != ['cf-diff']):
        raise ValueError('--refresh requires only cf-diff')
    build_inventory = resolve_targets(selected, args.workspace)
    targets = coverage_shard(build_inventory, args.shard) if args.shard else build_inventory
    if args.refresh:
        target = targets['cf-diff']
        targets['cf-diff'] = target._replace(argv=(*target.argv, '--refresh'))
    plans = round_plan(targets, rounds)
    plan = {'rounds': rounds, 'jobs': args.jobs, 'workspace': args.workspace, 'targets': list(targets),
            'purpose': 'coverage' if coverage else
                       'diagnostic' if rounds == 3 else 'development',
            'repetition_policy': 'complete-once-timing-three', 'round_plan': plan_summary(plans),
            'exclusive': [name for name, target in targets.items() if target.exclusive],
            'preparation_processes': len(targets),
            'test_processes': sum(len(planned) for planned in plans),
            'inventory_verified': False,
            'failure_policy': 'collect-all' if args.keep_going else 'stop-scheduling'}
    if args.list:
        print(json.dumps(plan, indent=2))
        return 0
    inputs = verify_selected_inputs(targets)
    source = source_identity()
    run_id = f'{time.strftime("%Y%m%dT%H%M%S")}-{uuid.uuid4().hex[:8]}'
    directory = ROOT / '.temp/gate-run' / run_id
    directory.mkdir(parents=True, mode=0o700)
    report = {**plan, 'source_sha256': source,
        'source_scope': ('tracked repository inputs including docs/references; excludes generated Python caches '
                         'and unconsumed docs plans/history'),
        'revision': subprocess.check_output(
        ['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip(), 'inputs': inputs,
        'host': platform.platform(), 'cpus': os.cpu_count(),
        'rustc': subprocess.check_output(['rustc', '-Vv'], text=True).strip(),
        'rustflags': os.environ.get('RUSTFLAGS', ''),
        'encoded_rustflags': os.environ.get('CARGO_ENCODED_RUSTFLAGS', '').split('\x1f'),
        'coverage_rustflags': os.environ.get('__CARGO_LLVM_COV_RUSTC_WRAPPER_RUSTFLAGS', '').split('\x1f'),
        'results': [], 'status': 'failed'}
    start = time.monotonic()
    cpu_start = child_cpu_seconds()
    try:
        ci_progress('workspace', 'compile', 'START')
        try:
            artifacts, report['build'] = build_targets(
                build_inventory, directory, args.workspace,
                **({'coverage_targets': targets} if args.shard else {}))
        except BaseException:
            ci_progress('workspace', 'compile', 'FAIL', round(time.monotonic() - start, 2))
            raise
        ci_progress('workspace', 'compile', 'PASS', round(time.monotonic() - start, 2))
        preparation_start = time.monotonic()
        prepared = run_round(
            {name: target._replace(exclusive=False) for name, target in targets.items()},
            artifacts, directory / 'prepare', args.jobs, partial(execute_target, list_only=True))
        report['preparation'] = {'seconds': time.monotonic() - preparation_start,
                                 'processes_executed': len(prepared), 'targets': prepared}
        if len(prepared) != len(targets) or any(result['exit_code'] for result in prepared):
            raise RuntimeError('test harness preparation failed; no product tests started')
        targets = verify_case_inventory(targets, prepared, args.workspace)
        plans = round_plan(targets, rounds)
        report['round_plan'] = plan_summary(plans)
        report['inventory_verified'] = True
        report['test_cases'] = sum(len(target.cases) for planned in plans for target in planned.values())
        for number, planned in enumerate(plans, 1):
            print(f'Gate round {number}/{len(plans)}; jobs={args.jobs}; targets={len(planned)}', flush=True)
            round_start = time.monotonic()
            results = run_round(planned, artifacts, directory / f'round-{number}', args.jobs,
                                **({'keep_going': True} if args.keep_going else {}))
            report['results'].append({'round': number, 'seconds': time.monotonic() - round_start,
                                      'targets': results})
            if len(results) != len(planned) or any(result['exit_code'] for result in results):
                raise RuntimeError('Gate failed; no retries or subsequent rounds')
        report['status'] = 'passed'
    except (Exception, KeyboardInterrupt) as error:
        report['error'] = str(error)
        # Evidence writes can fail too; emit the original cause before touching storage.
        print(report['error'], file=sys.stderr, flush=True)
    finally:
        report['seconds'] = time.monotonic() - start
        report['child_cpu_seconds'] = child_cpu_seconds() - cpu_start
        report['test_processes_executed'] = sum(len(r['targets']) for r in report['results'])
        report['test_cases_passed'] = sum(result.get('cases_passed', 0)
                                          for r in report['results'] for result in r['targets'])
        try:
            write_contract_report(directory, report)
        except (OSError, ValueError, KeyError, TypeError) as error:
            report['contract_report_error'] = str(error)
            report['status'] = 'failed'
        if report['status'] != 'passed':
            failed = ROOT / '.temp/gate-run/failed'
            try:
                failed.mkdir(exist_ok=True)
                destination = failed / run_id
                if destination.exists():
                    raise RuntimeError(f'refusing to overwrite retained evidence: {destination}')
                os.rename(_win_long_path(directory), _win_long_path(destination))
                # Keep report paths accurate after retaining the failed run.
                report = json.loads(json.dumps(report).replace(
                    json.dumps(str(directory))[1:-1],
                    json.dumps(str(destination))[1:-1],
                ))
                directory = destination
            except OSError as error:
                report['retention_error'] = str(error)
                print(f'Gate evidence retention failed: {error}', file=sys.stderr, flush=True)
        try:
            (directory / 'report.json').write_text(json.dumps(report, indent=2) + '\n')
        except OSError as error:
            report['status'] = 'failed'
            print(f'Gate report write failed: {error}', file=sys.stderr, flush=True)
        else:
            print(f'Gate {report["status"]}: {report["seconds"]:.2f}s; report={directory / "report.json"}', flush=True)
    return 0 if report['status'] == 'passed' else 1


if __name__ == '__main__':
    prevent_macos_sleep()
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        print(str(error), file=sys.stderr)
        sys.exit(1)
