# Changelog

## [0.5.0](https://github.com/bxrne/tau/compare/pytau-v0.4.0...pytau-v0.5.0) (2026-12-12)


### Features

* **libtau:** add lens and database info summaries ([8e781ed](https://github.com/bxrne/tau/commit/8e781ed9bb1c0a444b2ec9fdde47e0a9c5fb52ad))
* **libtau:** add optional hybrid-signed WAL entries ([84356b1](https://github.com/bxrne/tau/commit/84356b1f6c4e0e162b4c59b4ef5280aad05c07a4))

## [0.4.0](https://github.com/bxrne/tau/compare/pytau-v0.3.0...pytau-v0.4.0) (2026-12-12)


### Features

* **pytau:** publish wheels for macOS, Windows and Linux ARM ([8233be3](https://github.com/bxrne/tau/commit/8233be3f7817e6e7a20ec2e989e240a9b05a6be0))

## [0.3.0](https://github.com/bxrne/tau/compare/pytau-v0.2.0...pytau-v0.3.0) (2026-12-12)


### Features

* **query:** pin as_of reads across lens types ([0599a5e](https://github.com/bxrne/tau/commit/0599a5ef538ff8400c7dbbad256e6fa05f25c8e1))


### Bug Fixes

* **deps:** resolve Dependabot alerts for Pillow, soupsieve and css-what ([d79a6ac](https://github.com/bxrne/tau/commit/d79a6ac7560c79e5ebdf17417cf71165bf4628b8))

## [0.2.0](https://github.com/bxrne/tau/compare/pytau-v1.0.0...pytau-v0.2.0) (2026-12-09)


### ⚠ BREAKING CHANGES

* **pytau:** require python 3.10

### Features

* accept numpy scalars and release the gil on engine calls ([a8f9ea3](https://github.com/bxrne/tau/commit/a8f9ea309411e4f84c8b82c37fc5265d5f36f961))
* add initial uv.lock file for pytau crate configuration ([36ac0b1](https://github.com/bxrne/tau/commit/36ac0b163030a7008b7ab530f7ad8e787bca7414))
* add libtau dependency and enhance README with usage examples ([4762f8d](https://github.com/bxrne/tau/commit/4762f8d5d74e375936e5fe1091ea820eb03aea48))
* **pytau:** add DType and numpy/pandas interoperability ([63a6b27](https://github.com/bxrne/tau/commit/63a6b27c8a78192c6eebaee11d3a8de298a0facb))
* **pytau:** require python 3.10 ([6501504](https://github.com/bxrne/tau/commit/6501504b50263b5434d0191258c7eaf4414816b9))
* **pytau:** typed Pythonic API with expressions, lens indexing and context managers ([82a04bc](https://github.com/bxrne/tau/commit/82a04bc9e495c3c567e16d02e4f6a2505ca30453))


### Bug Fixes

* durability, wire-format, atomicity, verification and release defects ([ce69dd9](https://github.com/bxrne/tau/commit/ce69dd999c141c81eaa7c85abd50a733de05b084))

## [1.0.0](https://github.com/bxrne/tau/compare/pytau-v0.1.0...pytau-v1.0.0) (2026-12-08)


### ⚠ BREAKING CHANGES

* **pytau:** require python 3.10

### Features

* **pytau:** require python 3.10 ([6501504](https://github.com/bxrne/tau/commit/6501504b50263b5434d0191258c7eaf4414816b9))

## 0.1.0 (2026-12-08)


### Features

* accept numpy scalars and release the gil on engine calls ([a8f9ea3](https://github.com/bxrne/tau/commit/a8f9ea309411e4f84c8b82c37fc5265d5f36f961))
* add initial uv.lock file for pytau crate configuration ([36ac0b1](https://github.com/bxrne/tau/commit/36ac0b163030a7008b7ab530f7ad8e787bca7414))
* add libtau dependency and enhance README with usage examples ([4762f8d](https://github.com/bxrne/tau/commit/4762f8d5d74e375936e5fe1091ea820eb03aea48))
* **pytau:** typed Pythonic API with expressions, lens indexing and context managers ([82a04bc](https://github.com/bxrne/tau/commit/82a04bc9e495c3c567e16d02e4f6a2505ca30453))


### Bug Fixes

* durability, wire-format, atomicity, verification and release defects ([ce69dd9](https://github.com/bxrne/tau/commit/ce69dd999c141c81eaa7c85abd50a733de05b084))
