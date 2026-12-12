# samael 0.0.22, patched

A copy of [samael](https://github.com/njaremko/samael) 0.0.22 (MIT, see `LICENSE`), the
SAML 2.0 library `fraiseql-auth` and `fraiseql-server` use, wired in by the workspace's
`[patch.crates-io]`. It carries four changes 0.0.22 does not, all about memory the
signature reduction allocates through libxml2. Delete it once a samael release carries
equivalents.

## What differs from 0.0.22

Reducing a response to its signed element (`reduce_xml_to_signed`, which every SAML
sign-in runs) parses the response, moves the signed element to the document root when it
is not already there, and removes the nodes no signature covers. Measured as heap in use
over repeated reductions, 0.0.22 kept about 2.7 KB allocated per reduction of an
assertion-signed response with libxml 0.3.3, and about 8 KB with libxml 0.3.21 or later,
where a response-signed one keeps about 6 KB as well. AddressSanitizer reports none of it
at exit.

1. **libxml `=0.3.21`, not `=0.3.3`.** 0.3.3's `Node::get_namespaces` never freed the
   array `xmlGetNsList` returns; samael calls it for every element it moves. Pinned, as
   upstream pins it. 0.3.22 and later build with bindgen 0.73 (syn 3), which nothing else
   in the workspace needs; their memory fixes are in calls samael does not make.
2. **The replaced document root is freed** (`move_output_root_to_document_root`).
   `xmlDocSetRootElement` detaches the old root and returns it, and 0.0.22 discarded it.
   libxml 0.3.21's `Node` never frees a node that still names its document, and
   `xmlFreeDoc` no longer reaches a detached one, so it is freed here, while the document
   is alive. First `xmlReconciliateNs` points the moved element's namespace references at
   the declarations preserved on it: a response that declares the assertion's prefix only
   on the `Response` would otherwise leave them pointing into the tree being freed.
3. **Each node removed as unsigned is freed** (`prune_unverified_nodes`), for the same
   reason as the old root.
4. **`xmlNodeGetContent`'s result is freed with `xmlFree`** (`get_attribute_value`), not
   `libc::free`: libxml2 allocated it, and may have been given another allocator.

Both freeing sites leave the node's Rust wrapper marked linked, which libxml's `Node`
never frees on drop, so no wrapper touches a freed node again.

The manifest adds `publish = false` and `[lib] test = false`.

## What is left out

Upstream's CI, nix and devenv files, its lockfile, and `test_vectors/`. The vectors hold
the private keys and certificates samael's unit tests sign with, and those tests read
them, hence `test = false`. Run against the vectors, the upstream suite passes unchanged
on this copy (86 tests).

## The test

`tests/xml_memory.rs` installs a counting allocator into libxml2 (`xmlMemSetup`), which
xmlsec allocates through too, and sets glibc's `M_PERTURB` so that a read of freed memory
corrupts the output instead of passing by chance. It reduces three shapes, assertion
signed, assertion signed with its prefix declared only on the `Response`, and response
signed, and requires the expected output each time and no growth in live blocks after
warm-up. Each of the four changes, undone alone, fails it.

The crate is outside the workspace (`exclude = ["vendor"]`), so it has its own lockfile:

```sh
cargo test --manifest-path vendor/samael/Cargo.toml --locked --test xml_memory
```

## Removing it

When a samael release carries these changes: delete `vendor/`, the `[patch.crates-io]`
entry and the `exclude` in the root `Cargo.toml`, the `COPY vendor` line in `Dockerfile`,
`"!vendor/**"` in `.dagger/image.go`, and the `vendor/samael` line in the SAML leg of
`.dagger/main.go`. A build that takes `fraiseql-auth` from crates.io never sees this copy:
it resolves samael from crates.io.
