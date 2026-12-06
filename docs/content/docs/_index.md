+++
title = "Documentation"
sort_by = "title"
paginate_by = 20
template = "section.html"
page_template = "page.html"
+++

Reference for Tau, the embeddable bitemporal time-series engine. The data
model, the engine internals, the Python API, the storage drivers and the
verification method.

- [Overview](/docs/overview/). The bitemporal interval model, layers, lenses, expressions and compaction.
- [How it works](/docs/how-it-works/). Storage internals, the WAL, compaction algorithms and design decisions.
- [Python](/docs/pytau/). The complete `tau` module reference.
- [Tutorial](/docs/tutorial/). A correction and audit story, in Python and in Rust.
- [Examples](/docs/examples/). Short, copy-pasteable snippets for common workloads.
- [Verification](/docs/testing/). Verus proofs and Hegel property tests.

**Long form.** Start with [Overview](/docs/overview/) for the data model, then
[How it works](/docs/how-it-works/) for the storage internals.
