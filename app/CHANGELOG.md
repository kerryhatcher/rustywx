# Changelog

## [0.12.0](https://github.com/kerryhatcher/rustywx/compare/v0.11.0...v0.12.0) (2026-11-29)


### Features

* **ci:** enforce Rust 1.88 MSRV and locked builds ([#63](https://github.com/kerryhatcher/rustywx/issues/63)) ([ad31f90](https://github.com/kerryhatcher/rustywx/commit/ad31f9001ca90335b95154657bf388842f6a067a))
* **release:** verify native release packages before publication ([#69](https://github.com/kerryhatcher/rustywx/issues/69)) ([c90eb66](https://github.com/kerryhatcher/rustywx/commit/c90eb668878c60d17173c9c9e9a78a709e99bf97))


### Bug Fixes

* **background:** recover a closed shared parse worker ([#66](https://github.com/kerryhatcher/rustywx/issues/66)) ([ea67f80](https://github.com/kerryhatcher/rustywx/commit/ea67f807863938f185b1f70023a8dfddb1ceedce))
* **map:** measure toolbar controls to prevent overlap on narrow windows ([#55](https://github.com/kerryhatcher/rustywx/issues/55)) ([44f3073](https://github.com/kerryhatcher/rustywx/commit/44f30733871001f16ee3e223cacc3843c77f01ce))
* **map:** suppress horizontally clipped legends ([#56](https://github.com/kerryhatcher/rustywx/issues/56)) ([22e536e](https://github.com/kerryhatcher/rustywx/commit/22e536e6a46de02f3ea3672c3795eff26b5e8672))
* **toolbar:** render toggle checks with symbol font ([#61](https://github.com/kerryhatcher/rustywx/issues/61)) ([9bc6b7c](https://github.com/kerryhatcher/rustywx/commit/9bc6b7c83902ee14aa01c81f62ee4f527535f588)), closes [#37](https://github.com/kerryhatcher/rustywx/issues/37)
* **tropical:** expire stalled a-deck parse slots ([3017aaa](https://github.com/kerryhatcher/rustywx/commit/3017aaab05ba5a9065491094fd83c6e15b051946))
* **tropical:** handle A-deck 404 without stale failure/toast state ([#54](https://github.com/kerryhatcher/rustywx/issues/54)) ([bca657b](https://github.com/kerryhatcher/rustywx/commit/bca657b41165e8d0535e47b456d25508eb234080))
* **tropical:** keep NHC GIS overlays when the cone layer is missing ([#62](https://github.com/kerryhatcher/rustywx/issues/62)) ([e8dd9f4](https://github.com/kerryhatcher/rustywx/commit/e8dd9f44b5f3a835909054a8de9e99ede1dd6a64))
* **tropical:** measure legend text fit with bundled fonts ([b4b4e19](https://github.com/kerryhatcher/rustywx/commit/b4b4e19c9f63b454d8680707f21b82dfcfd7c4cb))
* **tropical:** polish guidance rendering and file parsing ([feabf87](https://github.com/kerryhatcher/rustywx/commit/feabf87f78c023f8f1d54a21f65042dba71843d1))
* **tropical:** preserve drawable guidance across incomplete cycles ([b0624a7](https://github.com/kerryhatcher/rustywx/commit/b0624a772a291b8580d1b1fed7d56b6aa9b5c540))
* **tropical:** preserve NHC KML contours ([#64](https://github.com/kerryhatcher/rustywx/issues/64)) ([6649bc1](https://github.com/kerryhatcher/rustywx/commit/6649bc16951760cafca4b2c3d032fd1d4b8b48f0))
* **tropical:** resolve render regressions in dashes, GIS joins and legends ([#59](https://github.com/kerryhatcher/rustywx/issues/59)) ([6891944](https://github.com/kerryhatcher/rustywx/commit/6891944234e13f71e2aad1ae8955b6bd0658c526)), closes [#31](https://github.com/kerryhatcher/rustywx/issues/31)
* **tropical:** verify GIS track identity before OFCL suppression ([139f928](https://github.com/kerryhatcher/rustywx/commit/139f928e437654451a0401f9f8fb093ea4a5a698))

## [0.11.0](https://github.com/kerryhatcher/rustywx/compare/v0.10.2...v0.11.0) (2026-11-29)


### Features

* make first-load processing non-blocking ([081df73](https://github.com/kerryhatcher/rustywx/commit/081df73251798defeeabdb35c63ddec70988b854))
* **tropical:** spaghetti model guidance overlay ([#25](https://github.com/kerryhatcher/rustywx/issues/25)) ([2519787](https://github.com/kerryhatcher/rustywx/commit/2519787c65f306d0d6002a5b491f4cb015b4129c))

## [0.10.2](https://github.com/kerryhatcher/rustywx/compare/v0.10.1...v0.10.2) (2026-08-21)


### Bug Fixes

* validate AppImage metadata on Ubuntu 22.04 ([6772b89](https://github.com/kerryhatcher/rustywx/commit/6772b895e60d03d0fa16c0555c2f9555b82ef9e3))

## [0.10.1](https://github.com/kerryhatcher/rustywx/compare/v0.10.0...v0.10.1) (2026-08-21)


### Bug Fixes

* retain generated AppImage zsync metadata ([3254938](https://github.com/kerryhatcher/rustywx/commit/325493824fd1057510dbddf53af4067175a7dc89))

## [0.10.0](https://github.com/kerryhatcher/rustywx/compare/v0.9.0...v0.10.0) (2026-08-20)


### Features

* add AppImage releases and native Wayland support ([0f1a5cd](https://github.com/kerryhatcher/rustywx/commit/0f1a5cd88137999d48dd43cd6beb945fb9e6220d))


### Bug Fixes

* satisfy current Clippy pixel checks ([ff6799f](https://github.com/kerryhatcher/rustywx/commit/ff6799f5c074b36c8cbbedcca4b67dd9ba23c603))

## [0.8.0](https://github.com/kerryhatcher/rustywx/compare/v0.7.3...v0.8.0) (2026-07-23)


### Features

* fuzzy multi-variable non-met classifier ([#14](https://github.com/kerryhatcher/rustywx/issues/14)) ([5f88246](https://github.com/kerryhatcher/rustywx/commit/5f88246775d89d55d87f1666344e74f2ee999f2d))
* opt-in reflectivity radial gap-fill ([#15](https://github.com/kerryhatcher/rustywx/issues/15)) ([5813f2f](https://github.com/kerryhatcher/rustywx/commit/5813f2fa87ca96f4cdd2abcf8d78fe1648755680))
* velocity dealiasing (Nyquist unfold) ([#10](https://github.com/kerryhatcher/rustywx/issues/10)) ([90a92e7](https://github.com/kerryhatcher/rustywx/commit/90a92e736c03de06aeee279a93f855a63e11eaf8))

## [0.7.3](https://github.com/kerryhatcher/rustywx/compare/v0.7.2...v0.7.3) (2026-07-22)


### Bug Fixes

* validate automated release pipeline (v0.7.2 test release) ([05e0c7c](https://github.com/kerryhatcher/rustywx/commit/05e0c7cc533b3c0b0d8073d9f580b7a943aceeec))

## [0.7.2](https://github.com/kerryhatcher/rustywx/compare/v0.7.1...v0.7.2) (2026-07-22)


### Bug Fixes

* validate automated release pipeline (v0.7.2 test release) ([05e0c7c](https://github.com/kerryhatcher/rustywx/commit/05e0c7cc533b3c0b0d8073d9f580b7a943aceeec))
