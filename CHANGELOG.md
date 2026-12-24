# Changelog

## [0.6.0](https://github.com/mhajder/tftp-rs/compare/v0.5.1...v0.6.0) (2026-12-24)


### 🚀 Features

* add a --single-port option ([d111e9c](https://github.com/mhajder/tftp-rs/commit/d111e9c75bc1343e6609c63376d97f2761b36848)), refs [#63](https://github.com/mhajder/tftp-rs/issues/63)


### 📦 Build

* **deps:** bump the cargo-dependencies group with 2 updates ([#64](https://github.com/mhajder/tftp-rs/issues/64)) ([98c412f](https://github.com/mhajder/tftp-rs/commit/98c412f66b370cd52ba37dacf2db79b0cde52735))

## [0.5.1](https://github.com/mhajder/tftp-rs/compare/v0.5.0...v0.5.1) (2026-12-20)


### 📦 Build

* **deps:** bump the cargo-dependencies group across 1 directory with 4 updates ([#62](https://github.com/mhajder/tftp-rs/issues/62)) ([1feb3e2](https://github.com/mhajder/tftp-rs/commit/1feb3e2007369eb3a475ce2e2d463f1f47f10ed1))
* **dev:** keep only line tables in dev debug info ([3b44eba](https://github.com/mhajder/tftp-rs/commit/3b44eba00b02e8b59e6e928d0fbc06b7d64b9dbc))

## [0.5.0](https://github.com/mhajder/tftp-rs/compare/v0.4.3...v0.5.0) (2026-11-29)


### 🚀 Features

* add --http-bind to give the HTTP server its own address ([141dcd9](https://github.com/mhajder/tftp-rs/commit/141dcd92658c81abc014b4b44490f0a7e845fa43))
* cap the RFC 2349 timeout a client may ask for ([905ab83](https://github.com/mhajder/tftp-rs/commit/905ab83b19da445a795a02350e3a0e9e84e48b4b))
* **http:** resume downloads with byte ranges ([a26b21f](https://github.com/mhajder/tftp-rs/commit/a26b21f79bfc380a594d78f9128891e2ba725fe4))
* run without the dashboard when there is no terminal ([4c1b8ec](https://github.com/mhajder/tftp-rs/commit/4c1b8ec176f0235ff8e2a3d506ed1ff3bbd79dbe))
* serve from a pluggable storage handler ([4d6834b](https://github.com/mhajder/tftp-rs/commit/4d6834b790c1c2cd3968aba3c5089a2f9a8cd8a1)), closes [#52](https://github.com/mhajder/tftp-rs/issues/52)
* serve on a UDP socket the caller has already bound ([7ec634d](https://github.com/mhajder/tftp-rs/commit/7ec634de4fa9025bca7ad16a2a0a9b5c87848f8f))


### 🐛 Bug Fixes

* accept only plain path components in requested names ([6d3a821](https://github.com/mhajder/tftp-rs/commit/6d3a821649a04c98e140bae14103294efc4053c2))
* count a trailing netascii CR against the upload limit ([b526c88](https://github.com/mhajder/tftp-rs/commit/b526c88216bd3418d2c1691b72ce820fe1268aec))
* echo an upload's tsize only when it is a valid size ([129d01f](https://github.com/mhajder/tftp-rs/commit/129d01f8bc870ce376dee69faf1b9121f902df27))
* **http:** match content types without regard to extension case ([cb60839](https://github.com/mhajder/tftp-rs/commit/cb608393d621efc0cea06f69969512af5a7df72c))
* **http:** refuse methods other than GET and HEAD with 405 ([ecf89d0](https://github.com/mhajder/tftp-rs/commit/ecf89d0afe835769d121b8b39541a36d5fb98289))
* **http:** stop only on a true shutdown signal and wait for the task on exit ([1cd05f4](https://github.com/mhajder/tftp-rs/commit/1cd05f4fc6e755e8b6897b8ce33ae837a1cec591))
* recognise an oversized datagram on every platform ([8ad3d2b](https://github.com/mhajder/tftp-rs/commit/8ad3d2b1693b7c54439f40b61c5a35e1199c1400))
* refuse upload blocks longer than the negotiated block size ([de0d54c](https://github.com/mhajder/tftp-rs/commit/de0d54c79d950dd79565d1c82ea4340d1e961861))
* restore the terminal on panics, errors and signals ([71ec7cb](https://github.com/mhajder/tftp-rs/commit/71ec7cb27d6f6468b78b0a61311266ebc1484cb2))
* serve IPv4 clients on an IPv6 wildcard bind everywhere ([9bb1a1f](https://github.com/mhajder/tftp-rs/commit/9bb1a1f209836454624932e417e3b4e447e129c1))
* **ui:** escape control characters in names on the dashboard ([515626f](https://github.com/mhajder/tftp-rs/commit/515626f3137a36b70984382c106fc6f8e3cbd95e))
* **ui:** label unknown-size downloads as downloaded ([1de47f4](https://github.com/mhajder/tftp-rs/commit/1de47f4175f99b314cecd0bb4175cb4f1f767921))
* **ui:** show local time, and the full date in kept logs ([1cab473](https://github.com/mhajder/tftp-rs/commit/1cab4730428d6326bdf2ac5add406b3bd5c30eda))
* **ui:** walk the shared-files tree off the dashboard thread ([35a18cc](https://github.com/mhajder/tftp-rs/commit/35a18cc583df1850c125c4e4e96e95043960b713))


### 📚 Documentation

* add runnable examples ([680c3b1](https://github.com/mhajder/tftp-rs/commit/680c3b1821e5098c10c36a79b3de2fc6db9ba855))


### 🧩 CI

* build, lint and test on macOS and Windows ([#54](https://github.com/mhajder/tftp-rs/issues/54)) ([fda7e65](https://github.com/mhajder/tftp-rs/commit/fda7e65695d6fdbdb36cf694bb1fbaa35aa6d4d2))
* scan dependencies for vulnerability advisories ([26885f1](https://github.com/mhajder/tftp-rs/commit/26885f1e5288bc3f2f49120c0fa97f57e516e1fe))
* use conventional commit prefixes for dependabot ([c9656b4](https://github.com/mhajder/tftp-rs/commit/c9656b4c4e75c573f2e1c8d084bd5ce1f571fa65))


### 📦 Build

* check Cargo.toml ordering with cargo-sort in pre-commit ([4564d48](https://github.com/mhajder/tftp-rs/commit/4564d488d02e22c93e896a803c1c92a242bef7ec))
* check dependencies with cargo-deny in pre-commit ([6a47ec6](https://github.com/mhajder/tftp-rs/commit/6a47ec68e352297a5fd8355c9d0207ea0219f791))
* enable tokio's multi-threaded runtime only for the binary ([42246de](https://github.com/mhajder/tftp-rs/commit/42246de2c8909ced4e4a0b1405ef63347d4e2d27))
* rename the typos config to .typos.toml and skip the changelog ([aab98e7](https://github.com/mhajder/tftp-rs/commit/aab98e735ed7eb3bbcb6bb569cd76eb95b9abb6b))
* sort Cargo.toml sections with cargo-sort ([6c52233](https://github.com/mhajder/tftp-rs/commit/6c52233b313dd97bd344f473af309cc37684efdd))


### 🧪 Tests

* cover the dashboard, protocol edge cases and handler errors ([126dd17](https://github.com/mhajder/tftp-rs/commit/126dd1796639251366e1ed12663e293bc71eed80))
* run the block-number rollover test with windowed transfers ([41c6d5d](https://github.com/mhajder/tftp-rs/commit/41c6d5d9e977328e04bb8446af485cbd31f8252a))

## [0.4.3](https://github.com/mhajder/tftp-rs/compare/v0.4.2...v0.4.3) (2026-11-09)


### 🐛 Bug Fixes

* harden listener logging, reply budget and peer tracking ([28cc54b](https://github.com/mhajder/tftp-rs/commit/28cc54b1851736bea9a1bf2c0670deb8d171bb83))
* report panicked transfers and stop on a shutdown receiver that already reads true ([76ee366](https://github.com/mhajder/tftp-rs/commit/76ee3663ccca99531a4fae1bd6c5a2855daf399d))


### 🧹 Refactoring

* share formatting and error-reply helpers ([a691eff](https://github.com/mhajder/tftp-rs/commit/a691effcf1c57488a63ed86c7a593178e238c00a))


### 📚 Documentation

* document the library API and examples for docs.rs ([228f844](https://github.com/mhajder/tftp-rs/commit/228f844301ca2eb26c4d8a56f322cc8df1dbca80))
* point the README library section to docs.rs ([d41657b](https://github.com/mhajder/tftp-rs/commit/d41657b40f639de664473f442559366cd05e153d))
* restyle README and add contributing guide, security policy and issue templates ([baba74c](https://github.com/mhajder/tftp-rs/commit/baba74c2081f9d888416bb4ecd6925d0b6ce81af))


### 🧩 CI

* add Dependabot updates for pre-commit hooks ([e9a47a0](https://github.com/mhajder/tftp-rs/commit/e9a47a058f31f69d1e0cc77ae907e077458c4d47))
* add job timeouts to release workflow ([7baa33e](https://github.com/mhajder/tftp-rs/commit/7baa33eab76c84c39b7fec6b5aa1ee72b37e087a))
* pin actions to commit SHAs at latest versions ([#44](https://github.com/mhajder/tftp-rs/issues/44)) ([f11e8e5](https://github.com/mhajder/tftp-rs/commit/f11e8e50f0747264a77595849adcb553d75a11ea))
* publish to crates.io last and add checksums and provenance to releases ([7c36522](https://github.com/mhajder/tftp-rs/commit/7c36522a500548448b60668d468f1425e1867222))
* queue release runs so they never overlap ([4127cd6](https://github.com/mhajder/tftp-rs/commit/4127cd61350e4c888670aa16b5c1fcb4833f4704))


### 📦 Build

* add typos pre-commit hook ([b943f4c](https://github.com/mhajder/tftp-rs/commit/b943f4c8bcd63453a6b67333e54fdeae5710c173))
* package only source, tests and docs in the crate ([44c903c](https://github.com/mhajder/tftp-rs/commit/44c903cd43ccdb16856a55293685effbcb9013a0))
* update crate description, keywords and categories ([21220f8](https://github.com/mhajder/tftp-rs/commit/21220f89344350b13778fee0f9b37cb700862f1a))


### 🧪 Tests

* cover retries, completion, refusals and panics ([fdb4910](https://github.com/mhajder/tftp-rs/commit/fdb49100db2c78a9f7ff5ebcda13fc69fbf84aff))
* run integration tests against the real server ([37e080c](https://github.com/mhajder/tftp-rs/commit/37e080c4108f43991ae746d3f0dcbfb4d19fd51d))

## [0.4.2](https://github.com/mhajder/tftp-rs/compare/v0.4.1...v0.4.2) (2026-10-04)


### 🐛 Bug Fixes

* acknowledge the last block of an upload only once it is stored ([43a0acf](https://github.com/mhajder/tftp-rs/commit/43a0acf495c1cd2777de748b9a87ca3907f7bf70))
* answer out-of-sequence upload blocks without spending retries ([59c9a4e](https://github.com/mhajder/tftp-rs/commit/59c9a4e78bff1a7b72f374fa512c229492cecbbb))
* cap the dashboard's file tree as a whole, not per directory ([f6e761a](https://github.com/mhajder/tftp-rs/commit/f6e761a4f04456d7fcfea27f3f5803bcacb845f4))
* create an upload's staging file before acknowledging it ([b526d83](https://github.com/mhajder/tftp-rs/commit/b526d8334dcf9f9cac0bd1cfdd86a7b627894208))
* keep the HTTP server from handing out uploads in progress ([f3f9110](https://github.com/mhajder/tftp-rs/commit/f3f9110c45c07454dc331d6a38e40d8db78017f3))
* keep the listener running after a failed receive ([3400b84](https://github.com/mhajder/tftp-rs/commit/3400b846eeaa226dab8238b440fd19169db4c911))
* refuse a zero timeout and a block size below eight ([474eac3](https://github.com/mhajder/tftp-rs/commit/474eac3056e935e2d0f9576d90883fa6b72661da))
* refuse TFTP reads and writes of an upload's staging file ([89f141a](https://github.com/mhajder/tftp-rs/commit/89f141ab6a6c1c85004920046cf86e723c5b74a8))
* resend a download block only when its ACK times out ([b62a00f](https://github.com/mhajder/tftp-rs/commit/b62a00f060163fb9a881049087c8bbb461f6392a))
* stop a late window ACK from resending every later window ([140db1d](https://github.com/mhajder/tftp-rs/commit/140db1db5a591a5b650606772fab671b923dc271))


### 🧹 Refactoring

* share request dispatch and DATA encoding between reads and writes ([a244b6e](https://github.com/mhajder/tftp-rs/commit/a244b6e8dc404f9829d24d200ae16df84895ea59))

## [0.4.1](https://github.com/mhajder/tftp-rs/compare/v0.4.0...v0.4.1) (2026-09-17)


### 🐛 Bug Fixes

* answer a failed request with a TFTP ERROR packet ([f24d150](https://github.com/mhajder/tftp-rs/commit/f24d15008f6a6191837f4e11d1d6b9c9562f2dfa))
* answer a read request that names something other than a regular file ([b3f1067](https://github.com/mhajder/tftp-rs/commit/b3f10679a415e8988b62153b56a41d69b68edac7))
* bound the dashboard's directory walk and log buffer ([04101dd](https://github.com/mhajder/tftp-rs/commit/04101ddae66a6a486ce4da235833ef9b410dd694))
* bound the post-upload wait and promote on filesystems without hard links ([8f662d6](https://github.com/mhajder/tftp-rs/commit/8f662d6267d5811591cdc8fd5703dbe045532c93))
* bound the resends a windowed download will make without progress ([8822c90](https://github.com/mhajder/tftp-rs/commit/8822c9007617b67f54d1624335dd2b9815b7ad67))
* bound the transfers and the upload size a client can ask for ([7f96a9d](https://github.com/mhajder/tftp-rs/commit/7f96a9d6c9b3e9a843a05844c01f675e197f9cdc))
* count unexpected packets against the retry budget ([785ee0b](https://github.com/mhajder/tftp-rs/commit/785ee0b69d5176b6aa616c93e2511bc75f42d2a4))
* decide OACK retransmission by progress, not by block number ([c091b53](https://github.com/mhajder/tftp-rs/commit/c091b53a20c7561674aaf9d0e675699b18eb91cf))
* keep serving when nobody is reading the event channel ([727e317](https://github.com/mhajder/tftp-rs/commit/727e317857b944bf005d3078b8195944af4ce724))
* keep the bare --allow-overwrite form, and bind the HTTP port once ([5bae4ba](https://github.com/mhajder/tftp-rs/commit/5bae4ba61908102b1885a3b7715253801c0bfc9e))
* number windowed download blocks consecutively ([47c0651](https://github.com/mhajder/tftp-rs/commit/47c065131ecfa68b82a70eac8eba469897f8f76d))
* rate-limit replies to junk datagrams and keep accepting binary mode ([a1ad0e7](https://github.com/mhajder/tftp-rs/commit/a1ad0e763ec9df481acf8fc548d5d104c408c17e))
* refuse --disable-read together with --http-port ([3a4f044](https://github.com/mhajder/tftp-rs/commit/3a4f044afe308884660def711e054e8d2c77dc38))
* refuse an upload onto a directory before acknowledging it ([087802a](https://github.com/mhajder/tftp-rs/commit/087802a73640af739e5054feead066a138f8dd3e))
* repeat the OACK when an upload's first block is late ([b1a8aeb](https://github.com/mhajder/tftp-rs/commit/b1a8aeb0669b4ae731ef22653186bd2f78da8a47))
* restore --allow-overwrite, and probe binds the way the server binds ([cfc1543](https://github.com/mhajder/tftp-rs/commit/cfc1543d6360f1b8bfb158d4610ea0c466aab7eb))
* stage each upload under its own name and never clobber on promotion ([3ca3a91](https://github.com/mhajder/tftp-rs/commit/3ca3a915cdad173db1aeb2c45b3044774ac96435))
* stop a filename from forging entries in the log ([67fc4d2](https://github.com/mhajder/tftp-rs/commit/67fc4d25ac2dd8954014a75044521b32605d6f2a))
* stop reporting the file size as tsize for a netascii download ([ca822f4](https://github.com/mhajder/tftp-rs/commit/ca822f41dc49026065d0cbb3c048715b3cd29798))
* stop the directory listing from executing uploaded names and files ([3cb642c](https://github.com/mhajder/tftp-rs/commit/3cb642c17c4ad3d7be3b5cef8cee657719685557))
* survive stray datagrams, short reads, and a lost final ACK ([e4a529a](https://github.com/mhajder/tftp-rs/commit/e4a529a3350370b4e7130e61849f9d3ed0bb8c8b))
* tighten request parsing and keep a netascii transfer's last byte ([f352a93](https://github.com/mhajder/tftp-rs/commit/f352a9346c1127e525ec57680be6dd1881d0b04d))
* treat a repeated window acknowledgment as recovery, not as a stray ([b8755ad](https://github.com/mhajder/tftp-rs/commit/b8755adc1aad687026cba5fce9de8e36bcabbd06))


### 📚 Documentation

* correct the README where it no longer matches the server ([87c32a4](https://github.com/mhajder/tftp-rs/commit/87c32a4d775fabcac49ae1a8b1d33340d8fb3183))


### 📦 Build

* cut the release binary ([#39](https://github.com/mhajder/tftp-rs/issues/39)) ([03dafb5](https://github.com/mhajder/tftp-rs/commit/03dafb5498e5b01021247c319214e2fb6386d5f8))

## [0.4.0](https://github.com/mhajder/tftp-rs/compare/v0.3.2...v0.4.0) (2026-09-11)


### 🚀 Features

* bind TFTP sockets to a named network interface ([#28](https://github.com/mhajder/tftp-rs/issues/28)) ([79c4588](https://github.com/mhajder/tftp-rs/commit/79c45884712762f76f74332d7047dfb69fc60e83))
* expose an embeddable library API with optional dashboard dependencies ([#27](https://github.com/mhajder/tftp-rs/issues/27)) ([05c48b6](https://github.com/mhajder/tftp-rs/commit/05c48b6eb982b31cbb77a88e42de5f0e77be8388))


### 🐛 Bug Fixes

* let the HTTP file server bind a wildcard address ([#32](https://github.com/mhajder/tftp-rs/issues/32)) ([cdeb5a0](https://github.com/mhajder/tftp-rs/commit/cdeb5a00ac23a0639679a6fbefbc186136de9203))
* report an unusable bind, and scope --interface to every socket ([#33](https://github.com/mhajder/tftp-rs/issues/33)) ([119116d](https://github.com/mhajder/tftp-rs/commit/119116d5feb044bb8f81b87dbacfe5272c692fb1))

## [0.3.2](https://github.com/mhajder/tftp-rs/compare/v0.3.1...v0.3.2) (2026-04-06)


### 🐛 Bug Fixes

* crates.io authentication token for cargo publish in release workflow ([#16](https://github.com/mhajder/tftp-rs/issues/16)) ([26165ec](https://github.com/mhajder/tftp-rs/commit/26165eca20ed41d81db78727487d603c7b5708f5))

## [0.3.1](https://github.com/mhajder/tftp-rs/compare/v0.3.0...v0.3.1) (2026-04-06)


### 🐛 Bug Fixes

* update crates.io publishing to use OIDC authentication via rust-lang/crates-io-auth-action ([#14](https://github.com/mhajder/tftp-rs/issues/14)) ([c33fb82](https://github.com/mhajder/tftp-rs/commit/c33fb821fcaf69d73e814612c371859964b649e7))

## [0.3.0](https://github.com/mhajder/tftp-rs/compare/v0.2.0...v0.3.0) (2026-04-06)


### 🚀 Features

* add automated crates.io publishing workflow and clean up Cargo.toml categories ([#12](https://github.com/mhajder/tftp-rs/issues/12)) ([ee1e959](https://github.com/mhajder/tftp-rs/commit/ee1e959e5c17ca11a4a59f3c6b2f3ed028807d38))

## [0.2.0](https://github.com/mhajder/tftp-rs/compare/v0.1.0...v0.2.0) (2026-02-26)


### 🚀 Features

* **server:** add RFC option negotiation, windowed and netascii mode ([#7](https://github.com/mhajder/tftp-rs/issues/7)) ([8da71db](https://github.com/mhajder/tftp-rs/commit/8da71db25846c0762a92ab809b27a9da4f7bb80d))

## [0.1.0](https://github.com/mhajder/tftp-rs/compare/v0.0.1...v0.1.0) (2026-02-13)


### 🚀 Features

* initialize Rust TFTP server with TUI, HTTP, and CI ([e892710](https://github.com/mhajder/tftp-rs/commit/e89271072970b56b70c20197a9b521203c653eba))
