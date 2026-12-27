import type { RuntimeSnapshot } from "./protocol.js";

function record(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function invalid(): never {
  throw Object.assign(new Error("VERSION_INVARIANT_VIOLATION"), {
    stableCode: "VERSION_INVARIANT_VIOLATION",
  });
}

function jsonValue(value: unknown, depth: number): boolean {
  if (depth > 32) return false;
  if (value === null || typeof value === "string" || typeof value === "boolean")
    return true;
  if (typeof value === "number") return Number.isFinite(value);
  if (Array.isArray(value))
    return value.every((item) => jsonValue(item, depth + 1));
  if (
    !record(value) ||
    (Object.getPrototypeOf(value) !== Object.prototype &&
      Object.getPrototypeOf(value) !== null)
  )
    return false;
  return Object.values(value).every((item) => jsonValue(item, depth + 1));
}

/** Check the internal wire shape; Rust remains the authority for identity and policy. */
export function assertSnapshot(
  value: unknown,
): asserts value is RuntimeSnapshot {
  if (
    !record(value) ||
    Object.hasOwn(value, "pythonSnapshot") ||
    (value.pythonPreparedSha256 !== undefined &&
      (typeof value.pythonPreparedSha256 !== "string" ||
        !/^[0-9a-f]{64}$/.test(value.pythonPreparedSha256) ||
        value.contentKind !== "worker" ||
        typeof value.mainModule !== "string" ||
        !value.mainModule.endsWith(".py"))) ||
    value.schemaVersion !== 1 ||
    typeof value.loaderKey !== "string" ||
    typeof value.workerCodeSha256 !== "string" ||
    typeof value.routeGeneration !== "number" ||
    !Number.isSafeInteger(value.routeGeneration) ||
    value.routeGeneration < 0 ||
    !["worker", "assets_only"].includes(String(value.contentKind)) ||
    (value.contentKind === "worker" && typeof value.mainModule !== "string") ||
    (value.contentKind === "assets_only" && value.mainModule !== undefined) ||
    !Array.isArray(value.modules) ||
    !Array.isArray(value.workerLoaders) ||
    !record(value.env) ||
    !Array.isArray(value.bindings) ||
    !Array.isArray(value.services) ||
    !Array.isArray(value.containerClasses) ||
    !record(value.cachePolicy) ||
    typeof value.cachePolicy.enabled !== "boolean" ||
    typeof value.cachePolicy.failOpen !== "boolean" ||
    typeof value.cachePolicy.crossVersionCache !== "boolean" ||
    !record(value.cachePolicy.entrypoints)
  )
    invalid();
  const containerClasses = new Set<string>();
  const containerNamespaces = new Set<string>();
  if (value.containerClasses.length > 100) invalid();
  for (const declaration of value.containerClasses) {
    if (
      !record(declaration) ||
      typeof declaration.className !== "string" ||
      !/^[A-Za-z_$][A-Za-z0-9_$]{0,255}$/.test(declaration.className) ||
      typeof declaration.namespaceResourceId !== "string" ||
      declaration.namespaceResourceId.length > 128 ||
      declaration.namespaceResourceId.length === 0 ||
      typeof declaration.applicationName !== "string" ||
      !/^[A-Za-z0-9-]{1,63}$/.test(declaration.applicationName) ||
      typeof declaration.descriptorSha256 !== "string" ||
      !/^[0-9a-f]{64}$/.test(declaration.descriptorSha256) ||
      !record(declaration.images) ||
      Object.keys(declaration.images).length > 100 ||
      Object.keys(declaration.images).some(
        (name) => name.length === 0 || [...name].length > 128,
      ) ||
      Object.values(declaration.images).some(
        (image) =>
          typeof image !== "string" ||
          !/^[\x21-\x7e]{1,512}@sha256:[0-9a-f]{64}$/.test(image),
      ) ||
      new TextEncoder().encode(JSON.stringify(declaration.images)).byteLength >
        16 * 1024 ||
      containerClasses.has(declaration.className) ||
      containerNamespaces.has(declaration.namespaceResourceId)
    )
      invalid();
    containerClasses.add(declaration.className);
    containerNamespaces.add(declaration.namespaceResourceId);
  }
  for (const policy of Object.values(
    value.cachePolicy.entrypoints as Record<string, unknown>,
  )) {
    if (
      !record(policy) ||
      typeof policy.enabled !== "boolean" ||
      typeof policy.crossVersionCache !== "boolean"
    )
      invalid();
  }
  const loaderNames = new Set<string>();
  const loaderKeys = new Set<string>();
  for (const binding of value.workerLoaders as unknown[]) {
    if (
      !record(binding) ||
      typeof binding.name !== "string" ||
      !/^[A-Za-z_$][A-Za-z0-9_$]{0,63}$/.test(binding.name) ||
      binding.name.startsWith("__") ||
      binding.name.startsWith("OPEN_COMPUTE_") ||
      typeof binding.namespaceKey !== "string" ||
      !/^[0-9a-f]{64}\/[0-9a-f]{16}\/[0-9a-f]{64}$/.test(
        binding.namespaceKey,
      ) ||
      loaderNames.has(binding.name) ||
      loaderKeys.has(binding.namespaceKey)
    )
      invalid();
    loaderNames.add(binding.name);
    loaderKeys.add(binding.namespaceKey);
  }
  if (value.observability !== undefined) {
    const item = value.observability;
    if (
      !record(item) ||
      item.schemaVersion !== 1 ||
      typeof item.instanceId !== "string" ||
      typeof item.workerId !== "string" ||
      typeof item.scriptName !== "string" ||
      typeof item.versionId !== "string" ||
      (item.deploymentId !== undefined &&
        typeof item.deploymentId !== "string") ||
      typeof item.routeGeneration !== "number" ||
      !Number.isSafeInteger(item.routeGeneration) ||
      item.routeGeneration < 1 ||
      typeof item.observabilityGeneration !== "number" ||
      !Number.isSafeInteger(item.observabilityGeneration) ||
      item.observabilityGeneration < 1 ||
      typeof item.enabled !== "boolean" ||
      typeof item.logsEnabled !== "boolean" ||
      typeof item.headSamplingRate !== "number" ||
      !Number.isFinite(item.headSamplingRate) ||
      item.headSamplingRate < 0 ||
      item.headSamplingRate > 1 ||
      typeof item.invocationLogs !== "boolean" ||
      typeof item.persist !== "boolean" ||
      item.routeGeneration !== value.routeGeneration
    ) {
      invalid();
    }
  }
  if (
    !Array.isArray(value.browserBindings) ||
    value.browserBindings.length > 100 ||
    value.browserBindings.some(
      (binding: unknown) =>
        !record(binding) ||
        typeof binding.name !== "string" ||
        !/^[A-Za-z_$][A-Za-z0-9_$]{0,63}$/.test(binding.name) ||
        typeof binding.descriptorSha256 !== "string" ||
        !/^[0-9a-f]{64}$/.test(binding.descriptorSha256),
    )
  )
    invalid();
  if (
    value.imagesBinding !== undefined &&
    (!record(value.imagesBinding) ||
      typeof value.imagesBinding.name !== "string" ||
      typeof value.imagesBinding.descriptorSha256 !== "string")
  )
    invalid();
  if (
    value.aiBinding !== undefined &&
    (!record(value.aiBinding) ||
      typeof value.aiBinding.name !== "string" ||
      typeof value.aiBinding.descriptorSha256 !== "string")
  )
    invalid();
  if (
    value.versionMetadataBinding !== undefined &&
    (!record(value.versionMetadataBinding) ||
      typeof value.versionMetadataBinding.name !== "string" ||
      typeof value.versionMetadataBinding.id !== "string" ||
      typeof value.versionMetadataBinding.timestampMs !== "number" ||
      !Number.isSafeInteger(value.versionMetadataBinding.timestampMs) ||
      typeof value.versionMetadataBinding.descriptorSha256 !== "string" ||
      (value.versionMetadataBinding.tag !== undefined &&
        typeof value.versionMetadataBinding.tag !== "string"))
  )
    invalid();
  if (
    value.assetBinding !== undefined &&
    (!record(value.assetBinding) || typeof value.assetBinding.name !== "string")
  )
    invalid();
  if (value.assets !== undefined) {
    if (
      !record(value.assets) ||
      !record(value.assets.manifest) ||
      !record(value.assets.routing) ||
      value.assets.manifest.schemaVersion !== 1 ||
      !Array.isArray(value.assets.manifest.entries) ||
      value.assets.routing.schemaVersion !== 1
    )
      invalid();
    for (const entry of value.assets.manifest.entries as unknown[]) {
      if (
        !record(entry) ||
        typeof entry.path !== "string" ||
        typeof entry.sha256 !== "string" ||
        typeof entry.size !== "number" ||
        !Number.isSafeInteger(entry.size) ||
        typeof entry.contentType !== "string"
      )
        invalid();
    }
  }
  if (value.contentKind === "assets_only" && value.assets === undefined)
    invalid();
  for (const module of value.modules as unknown[]) {
    if (
      !record(module) ||
      typeof module.name !== "string" ||
      module.name.startsWith("open-compute:") ||
      module.name.startsWith("cloudflare-internal:") ||
      typeof module.bytesBase64 !== "string" ||
      typeof module.type !== "string" ||
      ![
        "esModule",
        "commonJsModule",
        "python",
        "text",
        "json",
        "data",
        "wasm",
      ].includes(module.type)
    )
      invalid();
  }
  for (const binding of value.bindings as unknown[]) {
    if (
      !record(binding) ||
      typeof binding.name !== "string" ||
      typeof binding.bindingId !== "string" ||
      typeof binding.descriptorSha256 !== "string" ||
      typeof binding.capabilityVersion !== "number" ||
      !Number.isSafeInteger(binding.capabilityVersion)
    )
      invalid();
    switch (binding.kind) {
      case "workflow":
        break;
      case "queue_producer":
        if (
          typeof binding.queueId !== "string" ||
          typeof binding.queueLifecycleGeneration !== "number" ||
          !Number.isSafeInteger(binding.queueLifecycleGeneration)
        )
          invalid();
        break;
      case "kv_namespace":
      case "r2_bucket":
      case "d1_database":
      case "do_namespace":
      case "vectorize_index":
      case "ai_search_namespace":
      case "ai_search_instance":
      case "artifacts_namespace":
        if (
          typeof binding.resourceId !== "string" ||
          typeof binding.resourceSpecGeneration !== "number" ||
          !Number.isSafeInteger(binding.resourceSpecGeneration) ||
          !record(binding.permissions) ||
          typeof binding.permissions.read !== "boolean" ||
          typeof binding.permissions.write !== "boolean" ||
          (binding.namespacePrefix !== undefined &&
            typeof binding.namespacePrefix !== "string") ||
          (binding.namespaceNameKey !== undefined &&
            typeof binding.namespaceNameKey !== "string")
        )
          invalid();
        if (binding.limits !== undefined) {
          if (binding.kind !== "d1_database" || !record(binding.limits)) {
            invalid();
          }
          for (const key of Object.keys(binding.limits)) {
            if (
              key !== "maxResultRows" &&
              key !== "maxResultBytes" &&
              key !== "maxDatabaseBytes"
            ) {
              invalid();
            }
            const limitValue = binding.limits[key];
            if (
              limitValue !== undefined &&
              (typeof limitValue !== "number" ||
                !Number.isSafeInteger(limitValue) ||
                limitValue < 0)
            ) {
              invalid();
            }
          }
        }
        break;
      default:
        invalid();
    }
  }
  for (const service of value.services as unknown[]) {
    if (
      !record(service) ||
      service.schemaVersion !== 2 ||
      service.policyVersion !== 1 ||
      typeof service.name !== "string" ||
      !record(service.target) ||
      !(
        (service.target.kind === "worker" &&
          typeof service.target.workerId === "string") ||
        (service.target.kind === "extension" &&
          typeof service.target.name === "string" &&
          /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(service.target.name))
      ) ||
      typeof service.descriptorSha256 !== "string" ||
      (service.entrypoint !== undefined &&
        typeof service.entrypoint !== "string") ||
      (service.props !== undefined &&
        (!record(service.props) ||
          !jsonValue(service.props, 0) ||
          new TextEncoder().encode(JSON.stringify(service.props)).byteLength >
            64 * 1024))
    )
      invalid();
  }
}
