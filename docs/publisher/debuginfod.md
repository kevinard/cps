# Serve debug symbols over debuginfod

[Documentation](../README.md) · [Publishers](README.md)

`cps repo debuginfod` writes the ELF files of the current catalog as a static
[debuginfod](https://sourceware.org/elfutils/Debuginfod.html) tree. Debuggers
and profilers then fetch symbols by GNU build ID, without the `debug.symbols`
facet on the machine:

```sh
cps repo debuginfod --repo "$workspace/repo" \
    --trust-root "$workspace/repo/trust/1.json" --output /srv/cps/debuginfod
```

Each ELF file that packages ship under `/usr/lib/debug/`, such as the split
`.build-id` files and the kernel's `vmlinux` and `*.ko.debug`, becomes
`buildid/HEX/debuginfo`. Every other ELF file becomes `buildid/HEX/executable`.
CPS reads the build ID from the file's own note, not from its path. Files
without a build ID and compressed kernel modules (`.ko.zst`) are left out, and
there is no `source/` endpoint.

Run it after every publication. The tree only grows, so older boot
environments keep finding their symbols, and `cps-debuginfod.json` in the tree
records the payloads already read, so a rerun reads only new ones. When two
different files share a build ID, the first one exported keeps it and the
command prints a warning.

Serve the directory from any static HTTPS server. With NGINX, add a location to
the server block, such as the one `cps repo nginx-config` prints:

```nginx
location /debuginfod/buildid/ {
    alias /srv/cps/debuginfod/buildid/;
    default_type application/octet-stream;
}
```

Clients with elfutils or gdb built with debuginfod support list the URL in
`DEBUGINFOD_URLS`:

```sh
export DEBUGINFOD_URLS=https://packages.example.org/debuginfod
debuginfod-find debuginfo /usr/bin/tool
gdb /usr/bin/tool
```
