using Workerd = import "/workerd/workerd.capnp";

const ingressAddress :Text = "__OPEN_COMPUTE_INGRESS_ADDRESS__";
const doRouterRpcHost :Text = "do-router";
const doMaxObjectNameBytes :Text = "__OPEN_COMPUTE_DO_MAX_OBJECT_NAME_BYTES__";
const doMaxFetchBodyBytes :Text = "__OPEN_COMPUTE_DO_MAX_FETCH_BODY_BYTES__";
const doDispatchTimeoutMs :Text = "__OPEN_COMPUTE_DO_DISPATCH_TIMEOUT_MS__";
const doMaxInFlightDispatches :Text = "__OPEN_COMPUTE_DO_MAX_IN_FLIGHT_DISPATCHES__";
const doDiskStopWritesFreeBytes :Text = "__OPEN_COMPUTE_DO_DISK_STOP_WRITES_FREE_BYTES__";
const doDiskDegradedFreeBytes :Text = "__OPEN_COMPUTE_DO_DISK_DEGRADED_FREE_BYTES__";
const systemCompatibilityDate :Text = "__OPEN_COMPUTE_SYSTEM_COMPATIBILITY_DATE__";
const systemCompatibilityFlagsJson :Text = "__OPEN_COMPUTE_SYSTEM_COMPATIBILITY_FLAGS_JSON__";

const runtimeExtensions :List(Workerd.Extension) = [(modules = [
    (name = "cloudflare-internal:open-compute-do-id", internal = true,
      esModule = embed "dist/durable-objects/native-id.js"),
    (name = "cloudflare-internal:open-compute-host-policy", internal = true,
      esModule = embed "dist/loader/host-policy.js"),
    (name = "cloudflare-internal:open-compute-forwarding", internal = true,
      esModule = embed "dist/loader/forwarding.js"),
    (name = "open-compute:worker-loader", esModule = embed "dist/loader/worker-loader.js"),
    (name = "cloudflare-internal:open-compute-vectorize", internal = true,
      esModule = embed "dist/vectorize/facade.js"),
    (name = "cloudflare-internal:open-compute-browser", internal = true,
      esModule = embed "dist/browser/facade.js"),
    (name = "cloudflare-internal:open-compute-images", internal = true,
      esModule = embed "dist/images/facade.js"),
    (name = "cloudflare-internal:open-compute-ai", internal = true,
      esModule = embed "dist/ai/facade.js"),
    (name = "cloudflare-internal:open-compute-artifacts", internal = true,
      esModule = embed "dist/artifacts/facade.js"),
    (name = "cloudflare-internal:open-compute-assets", internal = true,
      esModule = embed "dist/assets/facade.js"),
    (name = "cloudflare-internal:open-compute-ai-search-namespace", internal = true,
      esModule = embed "dist/ai-search/namespace-binding.js"),
    (name = "cloudflare-internal:open-compute-ai-search-instance", internal = true,
      esModule = embed "dist/ai-search/instance-binding.js"),
  ])];

const config :Workerd.Config = (
  structuredLogging = true,
  extensions = .runtimeExtensions,
  services = [
    (name = "ingress", worker = .ingressWorker),
    (name = "loader-host", worker = .loaderHostWorker),
    (name = "builtin-kv", worker = .builtinKvWorker),
    (name = "builtin-d1", worker = .builtinD1Worker),
    (name = "browser-actions", worker = .browserActionsWorker),
    (name = "do-router", worker = .doHostWorker),
    (name = "do-storage", disk = (writable = true, allowDotfiles = true)),
    (name = "kv-do-storage", disk = (writable = true)),
    (name = "kv-blobs", disk = (writable = true)),
    (name = "d1-do-storage", disk = (writable = true)),
    (name = "cache-dir", cache = ()),
    (name = "assets-disk", disk = (writable = false)),
    # The address is deliberately omitted from the compiled config. ocd
    # injects a private Unix listener with --external-addr.
    (name = "runtime-source", external = (http = ())),
    (name = "binding-backend", external = (http = ())),
    (name = "observability-backend", external = (http = ())),
    (name = "outbound-network", network = (
      allow = ["network", "local"],
      deny = ["unix", "unix-abstract"],
      tlsOptions = (trustBrowserCas = true),
    )),
  ],

  sockets = [
    (name = "http", address = .ingressAddress, http = (capnpConnectHost = .doRouterRpcHost), service = "ingress"),
  ],
);

# One-shot Python preparation delegates DO capabilities to the running instance.
# This process has no Durable Object namespace, disk service, or storage directory.
const prepareConfig :Workerd.Config = (
  structuredLogging = true,
  extensions = .runtimeExtensions,
  services = [
    (name = "ingress", worker = .ingressWorker),
    (name = "loader-host", worker = .loaderHostWorker),
    (name = "builtin-kv", worker = .noKvWorker),
    (name = "builtin-d1", worker = .noD1Worker),
    (name = "browser-actions", worker = .browserActionsWorker),
    (name = "cache-dir", worker = .noCacheWorker),
    (name = "kv-blobs", worker = .noCacheWorker),
    (name = "assets-disk", worker = .noCacheWorker),
    (name = "do-router", external = (http = (
      capnpConnectHost = .doRouterRpcHost,
    ))),
    (name = "runtime-source", external = (http = ())),
    (name = "binding-backend", external = (http = ())),
    (name = "observability-backend", external = (http = ())),
    (name = "outbound-network", network = (
      allow = ["network", "local"],
      deny = ["unix", "unix-abstract"],
      tlsOptions = (trustBrowserCas = true),
    )),
  ],
  sockets = [
    (name = "http", address = .ingressAddress, http = (), service = "ingress"),
  ],
);

const noCacheWorker :Workerd.Worker = (
  compatibilityDate = .systemCompatibilityDate,
  modules = [
    (name = "no-cache.js", esModule = "export default { fetch() { return new Response(null, { status: 503 }); } };"),
  ],
);

const noKvWorker :Workerd.Worker = (
  compatibilityDate = .systemCompatibilityDate,
  compatibilityFlags = ["experimental", "rpc"],
  modules = [
    (name = "no-kv.js", esModule = "export class KVNamespace { fetch() { return new Response(null, { status: 503 }); } } export default { fetch() { return new Response(null, { status: 503 }); } };"),
  ],
  durableObjectNamespaces = [(
    className = "KVNamespace",
    uniqueKey = "open-compute-kv-prepare-v1",
  )],
  durableObjectStorage = (inMemory = void),
);

const noD1Worker :Workerd.Worker = (
  compatibilityDate = .systemCompatibilityDate,
  compatibilityFlags = ["experimental", "rpc"],
  modules = [
    (name = "no-d1.js", esModule = "export class D1Database { fetch() { return new Response(null, { status: 503 }); } } export default { fetch() { return new Response(null, { status: 503 }); } };"),
  ],
  durableObjectNamespaces = [(
    className = "D1Database",
    uniqueKey = "open-compute-d1-prepare-v1",
  )],
  durableObjectStorage = (inMemory = void),
);

const builtinKvWorker :Workerd.Worker = (
  compatibilityDate = .systemCompatibilityDate,
  compatibilityFlags = ["experimental", "rpc"],
  modules = [(name = "kv.js", bundled = "/workerd/kv.js")],
  durableObjectNamespaces = [(
    className = "KVNamespace",
    uniqueKey = "open-compute-kv-v1",
    enableSql = true,
  )],
  durableObjectStorage = (localDisk = "kv-do-storage"),
  bindings = [
    (name = "SHARD", durableObjectNamespace = "KVNamespace"),
    (name = "BLOBS", service = "kv-blobs"),
  ],
);

const builtinD1Worker :Workerd.Worker = (
  compatibilityDate = .systemCompatibilityDate,
  compatibilityFlags = ["experimental", "rpc"],
  modules = [(name = "d1.js", bundled = "/workerd/d1.js")],
  durableObjectNamespaces = [(
    className = "D1Database",
    uniqueKey = "open-compute-d1-v1",
    enableSql = true,
  )],
  durableObjectStorage = (localDisk = "d1-do-storage"),
  bindings = [
    (name = "DATABASE", durableObjectNamespace = "D1Database"),
  ],
);

const ingressWorker :Workerd.Worker = (
  compatibilityDate = .systemCompatibilityDate,
  compatibilityFlags = __OPEN_COMPUTE_SYSTEM_COMPATIBILITY_FLAGS__,
  modules = [
    (name = "gateway/ingress.js", esModule = embed "dist/gateway/ingress.js"),
    (name = "sockets/tunnel.js", esModule = embed "dist/sockets/tunnel.js"),
  ],
  bindings = [
    (name = "LOADER_HOST", service = "loader-host"),
    (name = "BROWSER_ACTIONS", service = "browser-actions"),
    (name = "DO_ROUTER", service = "do-router"),
  ],
  globalOutbound = "outbound-network",
);

const loaderHostWorker :Workerd.Worker = (
  compatibilityDate = .systemCompatibilityDate,
  compatibilityFlags = __OPEN_COMPUTE_SYSTEM_COMPATIBILITY_FLAGS__,
  modules = [
    (name = "loader/host.js", esModule = embed "dist/loader/host.js"),
    (name = "loader/python-prepare.js", esModule = embed "dist/loader/python-prepare.js"),
    (name = "loader/python-snapshot.js", esModule = embed "dist/loader/python-snapshot.js"),
    (name = "loader/dispatch.js", esModule = embed "dist/loader/dispatch.js"),
    (name = "loader/envelope.js", esModule = embed "dist/loader/envelope.js"),
    (name = "loader/transports.js", esModule = embed "dist/loader/transports.js"),
    (name = "durable-objects/identity.js", esModule = embed "dist/durable-objects/identity.js"),
    (name = "loader/namespaces.js", esModule = embed "dist/loader/namespaces.js"),
    (name = "loader/shared.js", esModule = embed "dist/loader/shared.js"),
    (name = "private-weak-map.js", esModule = embed "dist/private-weak-map.js"),
    (name = "bindings/private-transport.js", esModule = embed "dist/bindings/private-transport.js"),
    (name = "bindings/rpc-disposal.js", esModule = embed "dist/bindings/rpc-disposal.js"),
    (name = "cache/host.js", esModule = embed "dist/cache/host.js"),
    (name = "browser/host.js", esModule = embed "dist/browser/host.js"),
    (name = "images/host.js", esModule = embed "dist/images/host.js"),
    (name = "ai/host.js", esModule = embed "dist/ai/host.js"),
    (name = "vectorize/host.js", esModule = embed "dist/vectorize/host.js"),
    (name = "ai-search/host.js", esModule = embed "dist/ai-search/host.js"),
    (name = "observability/collector.js", esModule = embed "dist/observability/collector.js"),
    (name = "services/control.js", esModule = embed "dist/services/control.js"),
    (name = "services/deadline.js", esModule = embed "dist/services/deadline.js"),
    (name = "services/rpc-member.js", esModule = embed "dist/services/rpc-member.js"),
    (name = "services/transport.js", esModule = embed "dist/services/transport.js"),
    (name = "services/websocket-handoff.js", esModule = embed "dist/services/websocket-handoff.js"),
    (name = "assets/host.js", esModule = embed "dist/assets/host.js"),
    (name = "assets/router.js", esModule = embed "dist/assets/router.js"),
    (name = "workflows/host.js", esModule = embed "dist/workflows/host.js"),
    (name = "workflows/controller.js", esModule = embed "dist/workflows/controller.js"),
    (name = "loader/policy.js", esModule = embed "dist/loader/policy.js"),
    (name = "loader/modules.js", esModule = embed "dist/loader/modules.js"),
    (name = "loader/module-values.js", esModule = embed "dist/loader/module-values.js"),
    (name = "loader/snapshot.js", esModule = embed "dist/loader/snapshot.js"),
    (name = "builtin/kv.js", bundled = "/workerd/kv.js"),
    (name = "kv/host.js", esModule = embed "dist/kv/host.js"),
    (name = "kv/admin.js", esModule = embed "dist/kv/admin.js"),
    (name = "bindings/json-body.js", esModule = embed "dist/bindings/json-body.js"),
    (name = "artifacts/transport.js", esModule = embed "dist/artifacts/transport.js"),
    (name = "serialization/codec.js", esModule = embed "dist/serialization/codec.js"),
    (name = "serialization/encode.js", esModule = embed "dist/serialization/encode.js"),
    (name = "serialization/decode.js", esModule = embed "dist/serialization/decode.js"),
    (name = "serialization/format.js", esModule = embed "dist/serialization/format.js"),
    (name = "queues/native-adapter.js", esModule = embed "dist/queues/native-adapter.js"),
    (name = "queues/transport.js", esModule = embed "dist/queues/transport.js"),
    (name = "queues/frame.js", esModule = embed "dist/queues/frame.js"),
    (name = "queues/metrics.js", esModule = embed "dist/queues/metrics.js"),
    (name = "workflows/binding.js", esModule = embed "dist/workflows/binding.js"),
    (name = "workflows/codec.js", esModule = embed "dist/workflows/codec.js"),
    (name = "loader/bindings.js", esModule = embed "dist/loader/bindings.js"),
    (name = "bindings/native-construction.js", esModule = embed "dist/bindings/native-construction.js"),
    (name = "r2/transport.js", esModule = embed "dist/r2/transport.js"),
    (name = "r2/native-adapter.js", esModule = embed "dist/r2/native-adapter.js"),
    (name = "r2/validation.js", esModule = embed "dist/r2/validation.js"),
    (name = "builtin/d1.js", bundled = "/workerd/d1.js"),
    (name = "d1/sql.js", esModule = embed "dist/d1/sql.js"),
    (name = "d1/host.js", esModule = embed "dist/d1/host.js"),
    (name = "d1/admin.js", esModule = embed "dist/d1/admin.js"),
    (name = "sockets/tunnel.js", esModule = embed "dist/sockets/tunnel.js"),
  ],
  bindings = [
    (name = "LOADER", workerLoader = (id = "open-compute", inheritTails = true)),
    (name = "WORKER_LOADER_FACTORY", workerLoader = (id = "open-compute-public", factory = true)),
    (name = "HOST_EXTENSION_FACTORY", hostExtensionFactory = void),
    (name = "QUEUE_WIRE_CODEC", openComputeQueueCodec = void),
    (name = "RUNTIME_SOURCE", service = "runtime-source"),
    (name = "BINDING_BACKEND", service = "binding-backend"),
    (name = "OBSERVABILITY_BACKEND", service = "observability-backend"),
    (name = "CACHE_DIR", service = "cache-dir"),
    (name = "SHARD", durableObjectNamespace = (className = "KVNamespace", serviceName = "builtin-kv")),
    (name = "BLOBS", service = "kv-blobs"),
    (name = "DATABASE", durableObjectNamespace = (className = "D1Database", serviceName = "builtin-d1")),
    (name = "ASSETS_DISK", service = "assets-disk"),
    (name = "DO_ROUTER", service = "do-router"),
    (name = "OUTBOUND_NETWORK", service = "outbound-network"),
    (name = "DO_MAX_OBJECT_NAME_BYTES", text = .doMaxObjectNameBytes),
    (name = "DO_MAX_FETCH_BODY_BYTES", text = .doMaxFetchBodyBytes),
    (name = "DO_DISPATCH_TIMEOUT_MS", text = .doDispatchTimeoutMs),
    (name = "DO_MAX_IN_FLIGHT_DISPATCHES", text = .doMaxInFlightDispatches),
    (name = "SYSTEM_COMPATIBILITY_DATE", text = .systemCompatibilityDate),
    (name = "SYSTEM_COMPATIBILITY_FLAGS", json = .systemCompatibilityFlagsJson),
  ],
  cacheApiOutbound = "cache-dir",
  globalOutbound = "outbound-network",
);

const doHostWorker :Workerd.Worker = (
  compatibilityDate = .systemCompatibilityDate,
  compatibilityFlags = __OPEN_COMPUTE_SYSTEM_COMPATIBILITY_FLAGS__,
  modules = [
    (name = "durable-objects/router.js", esModule = embed "dist/durable-objects/router.js"),
    (name = "durable-objects/admission.js", esModule = embed "dist/durable-objects/admission.js"),
    (name = "durable-objects/errors.js", esModule = embed "dist/durable-objects/errors.js"),
    (name = "durable-objects/host.js", esModule = embed "dist/durable-objects/host.js"),
    (name = "containers/attachment.js", esModule = embed "dist/containers/attachment.js"),
    (name = "durable-objects/facet-manager.js", esModule = embed "dist/durable-objects/facet-manager.js"),
    (name = "durable-objects/host-protocol.js", esModule = embed "dist/durable-objects/host-protocol.js"),
    (name = "durable-objects/identity.js", esModule = embed "dist/durable-objects/identity.js"),
    (name = "loader/host.js", esModule = embed "dist/loader/host.js"),
    (name = "loader/python-prepare.js", esModule = embed "dist/loader/python-prepare.js"),
    (name = "loader/python-snapshot.js", esModule = embed "dist/loader/python-snapshot.js"),
    (name = "loader/dispatch.js", esModule = embed "dist/loader/dispatch.js"),
    (name = "loader/envelope.js", esModule = embed "dist/loader/envelope.js"),
    (name = "loader/transports.js", esModule = embed "dist/loader/transports.js"),
    (name = "loader/namespaces.js", esModule = embed "dist/loader/namespaces.js"),
    (name = "loader/shared.js", esModule = embed "dist/loader/shared.js"),
    (name = "private-weak-map.js", esModule = embed "dist/private-weak-map.js"),
    (name = "bindings/private-transport.js", esModule = embed "dist/bindings/private-transport.js"),
    (name = "bindings/rpc-disposal.js", esModule = embed "dist/bindings/rpc-disposal.js"),
    (name = "cache/host.js", esModule = embed "dist/cache/host.js"),
    (name = "browser/host.js", esModule = embed "dist/browser/host.js"),
    (name = "images/host.js", esModule = embed "dist/images/host.js"),
    (name = "ai/host.js", esModule = embed "dist/ai/host.js"),
    (name = "vectorize/host.js", esModule = embed "dist/vectorize/host.js"),
    (name = "ai-search/host.js", esModule = embed "dist/ai-search/host.js"),
    (name = "observability/collector.js", esModule = embed "dist/observability/collector.js"),
    (name = "services/control.js", esModule = embed "dist/services/control.js"),
    (name = "services/deadline.js", esModule = embed "dist/services/deadline.js"),
    (name = "services/rpc-member.js", esModule = embed "dist/services/rpc-member.js"),
    (name = "services/transport.js", esModule = embed "dist/services/transport.js"),
    (name = "services/websocket-handoff.js", esModule = embed "dist/services/websocket-handoff.js"),
    (name = "assets/host.js", esModule = embed "dist/assets/host.js"),
    (name = "assets/router.js", esModule = embed "dist/assets/router.js"),
    (name = "workflows/host.js", esModule = embed "dist/workflows/host.js"),
    (name = "workflows/controller.js", esModule = embed "dist/workflows/controller.js"),
    (name = "loader/policy.js", esModule = embed "dist/loader/policy.js"),
    (name = "loader/modules.js", esModule = embed "dist/loader/modules.js"),
    (name = "loader/module-values.js", esModule = embed "dist/loader/module-values.js"),
    (name = "loader/snapshot.js", esModule = embed "dist/loader/snapshot.js"),
    (name = "builtin/kv.js", bundled = "/workerd/kv.js"),
    (name = "kv/host.js", esModule = embed "dist/kv/host.js"),
    (name = "kv/admin.js", esModule = embed "dist/kv/admin.js"),
    (name = "bindings/json-body.js", esModule = embed "dist/bindings/json-body.js"),
    (name = "artifacts/transport.js", esModule = embed "dist/artifacts/transport.js"),
    (name = "serialization/codec.js", esModule = embed "dist/serialization/codec.js"),
    (name = "serialization/encode.js", esModule = embed "dist/serialization/encode.js"),
    (name = "serialization/decode.js", esModule = embed "dist/serialization/decode.js"),
    (name = "serialization/format.js", esModule = embed "dist/serialization/format.js"),
    (name = "queues/native-adapter.js", esModule = embed "dist/queues/native-adapter.js"),
    (name = "queues/transport.js", esModule = embed "dist/queues/transport.js"),
    (name = "queues/frame.js", esModule = embed "dist/queues/frame.js"),
    (name = "queues/metrics.js", esModule = embed "dist/queues/metrics.js"),
    (name = "workflows/binding.js", esModule = embed "dist/workflows/binding.js"),
    (name = "workflows/codec.js", esModule = embed "dist/workflows/codec.js"),
    (name = "loader/bindings.js", esModule = embed "dist/loader/bindings.js"),
    (name = "bindings/native-construction.js", esModule = embed "dist/bindings/native-construction.js"),
    (name = "r2/transport.js", esModule = embed "dist/r2/transport.js"),
    (name = "r2/native-adapter.js", esModule = embed "dist/r2/native-adapter.js"),
    (name = "r2/validation.js", esModule = embed "dist/r2/validation.js"),
    (name = "builtin/d1.js", bundled = "/workerd/d1.js"),
    (name = "d1/sql.js", esModule = embed "dist/d1/sql.js"),
    (name = "d1/host.js", esModule = embed "dist/d1/host.js"),
    (name = "d1/admin.js", esModule = embed "dist/d1/admin.js"),
    (name = "sockets/tunnel.js", esModule = embed "dist/sockets/tunnel.js"),
  ],
  bindings = [
    (name = "LOADER", workerLoader = (id = "open-compute", inheritTails = true)),
    (name = "WORKER_LOADER_FACTORY", workerLoader = (id = "open-compute-public", factory = true)),
    (name = "HOST_EXTENSION_FACTORY", hostExtensionFactory = void),
    (name = "QUEUE_WIRE_CODEC", openComputeQueueCodec = void),
    (name = "RUNTIME_SOURCE", service = "runtime-source"),
    (name = "BINDING_BACKEND", service = "binding-backend"),
    (name = "OBSERVABILITY_BACKEND", service = "observability-backend"),
    (name = "CACHE_DIR", service = "cache-dir"),
    (name = "SHARD", durableObjectNamespace = (className = "KVNamespace", serviceName = "builtin-kv")),
    (name = "BLOBS", service = "kv-blobs"),
    (name = "DATABASE", durableObjectNamespace = (className = "D1Database", serviceName = "builtin-d1")),
    (name = "ASSETS_DISK", service = "assets-disk"),
    (name = "DO_ROUTER", service = "do-router"),
    (name = "DO_HOST", durableObjectNamespace = "DoHost"),
    (name = "NATIVE_DO_ID", wrapped = (moduleName = "cloudflare-internal:open-compute-do-id")),
    (name = "OUTBOUND_NETWORK", service = "outbound-network"),
    (name = "DO_MAX_OBJECT_NAME_BYTES", text = .doMaxObjectNameBytes),
    (name = "DO_MAX_FETCH_BODY_BYTES", text = .doMaxFetchBodyBytes),
    (name = "DO_DISPATCH_TIMEOUT_MS", text = .doDispatchTimeoutMs),
    (name = "DO_MAX_IN_FLIGHT_DISPATCHES", text = .doMaxInFlightDispatches),
    (name = "DO_DISK_STOP_WRITES_FREE_BYTES", text = .doDiskStopWritesFreeBytes),
    (name = "DO_DISK_DEGRADED_FREE_BYTES", text = .doDiskDegradedFreeBytes),
    (name = "SYSTEM_COMPATIBILITY_DATE", text = .systemCompatibilityDate),
    (name = "SYSTEM_COMPATIBILITY_FLAGS", json = .systemCompatibilityFlagsJson),
  ],
  durableObjectNamespaces = [
    (
      className = "DoHost",
      uniqueKey = "open-compute-do-host-v1",
      enableSql = true,
    ),
  ],
  __OPEN_COMPUTE_CONTAINER_ENGINE__,
  durableObjectStorage = (localDisk = "do-storage"),
  cacheApiOutbound = "cache-dir",
  globalOutbound = "outbound-network",
);

const browserActionsWorker :Workerd.Worker = (
  compatibilityDate = .systemCompatibilityDate,
  compatibilityFlags = ["nodejs_compat"],
  globalOutbound = (name = "ingress", entrypoint = "NoOutbound"),
  modules = [(name = "browser/actions.js", esModule = embed "dist/browser/actions.js")],
  bindings = [
    (name = "BINDING_BACKEND", service = "binding-backend"),
  ],
);
