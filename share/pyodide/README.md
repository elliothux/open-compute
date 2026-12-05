# Fixed Pyodide bundle dependency

`pyodide_314.0.6_2026-08-17_13.capnp.bin.gz` is the platform-independent Python runtime bundle
selected for the workerd update. Git LFS stores it as a build input.
The sole authority is [`workerd.lock.json`](../../packages/runtime/workerd.lock.json), which records
the version, file names, compressed SHA-256, decompressed SHA-256, workerd Bazel target, and pinned
gzip compressor identity.

Workerd revision `d37a9a309131fec5c6c3a6ea6db15fe42904cd6a` pins the
[official payload](https://pyodide-capnp-bin.edgeworker.net/pyodide_314.0.6_2026-08-17_13.capnp.bin)
in its Bazel lock. The 13,717,384-byte payload has SHA-256
`be7045d1b63520c23a26c4e895b77d5eedc53736db7bb45063caa3f8c8dc6a71`.
The corresponding source build target is `//src/pyodide:pyodide.capnp.bin@rule@314.0.6`.

Compress the payload with Bun 1.3.14 `node:zlib` `gzipSync` at level 9. Use timestamp zero,
omit the filename, and set the gzip OS byte at offset 9 to 255. The 6,320,102-byte archive has
SHA-256 `bba56d947f46bca4866c6c8aaad1e58485f5626f62124e93a39edee7d0b8c330`.

Root `bun run build` verifies the LFS object and both digests. Cargo embeds the verified gzip in
the native `ocd` executable. Under the data-directory lock, runtime materialization decompresses
it into the private content-addressed runtime package and passes that directory to workerd through
`--pyodide-bundle-disk-cache-dir`. Production startup and Python execution do not download it.
