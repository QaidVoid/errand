# Changelog

What changed in each release, from the commit messages.
## [0.5.2] - 2026-12-11


### Features
- (agent) Surface spent provider quotas instead of retrying ([#160](https://github.com/QaidVoid/errand/pull/160)) ([58961d7](https://github.com/QaidVoid/errand/commit/58961d703c3d7149303c2cd8015cb14afb21d019))
- (broker) Carry a provider key in any header ([#157](https://github.com/QaidVoid/errand/pull/157)) ([60f99c2](https://github.com/QaidVoid/errand/commit/60f99c244354d08973341d4461698e604a1dd2f9))
- (chat) Add a daemon-wide chat request budget ([#162](https://github.com/QaidVoid/errand/pull/162)) ([339b17b](https://github.com/QaidVoid/errand/commit/339b17bd4f5c3624d26df310750fe9dfa51700aa))
- (collect) Report skipped roots and audit missing paths ([0484bb6](https://github.com/QaidVoid/errand/commit/0484bb67321316f536f8d478339747b460126f8d))
- (collect) Clean brokers and scan every state root ([d81357b](https://github.com/QaidVoid/errand/commit/d81357b954c376f626af98a4259a2e6d7b7fa589))
- (collect) Collect cold sessions from their record paths ([cb99eda](https://github.com/QaidVoid/errand/commit/cb99edaa9fed9f0a4772ec445441607f22bd5e86))
- (collect) Thread the storage plan through sweeps ([c4f74b5](https://github.com/QaidVoid/errand/commit/c4f74b5f03062acf33be6dfcbf87058ee52c0210))
- (config) Add storage configuration and reference ([7716276](https://github.com/QaidVoid/errand/commit/7716276e5141239b754d667a6a363ac3181f1aa5))
- (daemon) Keep credentials out of same-uid processes ([#159](https://github.com/QaidVoid/errand/pull/159)) ([9be7c7b](https://github.com/QaidVoid/errand/commit/9be7c7b31d59e446972195604866dce86c096dc1))
- (fleet) Show the node a session runs on in its status ([8389bc3](https://github.com/QaidVoid/errand/commit/8389bc3eda83296ac78dcef8fbd1851f0ce8e2a2))
- (fleet) Make channel pictures and clips on a node ([9935c11](https://github.com/QaidVoid/errand/commit/9935c113be60f101ac4c9346a583b7f7a9a10110))
- (fleet) Keep memory on the head and relay node commands ([6b880b6](https://github.com/QaidVoid/errand/commit/6b880b67e75ac79e6991daf71b0e1b374afb1606))
- (fleet) Show what a models refresh changed ([f543aa1](https://github.com/QaidVoid/errand/commit/f543aa11f306573b44666f5dad41dbf218d85c94))
- (fleet) Let the head ask nodes to refresh their models ([e6cf920](https://github.com/QaidVoid/errand/commit/e6cf920bfa8ded15adbfd64aa2290cd5a01ed8f6))
- (fleet) Carry model aliases in node heartbeats ([2248a0f](https://github.com/QaidVoid/errand/commit/2248a0f022e79d78269b3cb6cefca19b9183b251))
- (fleet) Place sessions on nodes over one link per node ([#169](https://github.com/QaidVoid/errand/pull/169)) ([7be3c4f](https://github.com/QaidVoid/errand/commit/7be3c4f8b77faa5fe899fcf2d85cf01bded9252b))
- (forge) Persist the poll cursor and poll conditionally ([#164](https://github.com/QaidVoid/errand/pull/164)) ([6852f7a](https://github.com/QaidVoid/errand/commit/6852f7a928b9690d0a4ce56bb6298c222d7a3164))
- (gateway) Guard the identify budget at startup ([#163](https://github.com/QaidVoid/errand/pull/163)) ([5d84304](https://github.com/QaidVoid/errand/commit/5d84304a29388de8a9444e9b4b0fde2c41a72ed0))
- (incus) Mount every available root in the cleanup guest ([62a3181](https://github.com/QaidVoid/errand/commit/62a3181d5b4681804daf8a0b4978917c54648288))
- (incus) Probe every root and check broker socket paths ([4288119](https://github.com/QaidVoid/errand/commit/4288119cb2de7d4589e3909fb3d075d99090e920))
- (node) Lay the groundwork for head and node roles ([#166](https://github.com/QaidVoid/errand/pull/166)) ([5e5bdf3](https://github.com/QaidVoid/errand/commit/5e5bdf3bd8629d02cabbb127b6a6117d0ad04a51))
- (sandbox) Label sandboxes by owning deployment ([#168](https://github.com/QaidVoid/errand/pull/168)) ([f0aa31e](https://github.com/QaidVoid/errand/commit/f0aa31ed77446124e4c1f8bffc353de7a7b7ba19))
- (sandbox) Probe bailey with the launch isolation flags ([#158](https://github.com/QaidVoid/errand/pull/158)) ([b15d911](https://github.com/QaidVoid/errand/commit/b15d911444900c08302e9996e710e8695a797cd7))
- (serve) Report root changes that need a restart ([f463d0c](https://github.com/QaidVoid/errand/commit/f463d0c757b710ce9b0b875d1b9a2190b474959b))
- (session) Keep the head link view enqueue-only ([#167](https://github.com/QaidVoid/errand/pull/167)) ([d91de7d](https://github.com/QaidVoid/errand/commit/d91de7d755c743d6a7c6551d6b48bd639bfe40f0))
- (session) Add a sequenced session event log ([#165](https://github.com/QaidVoid/errand/pull/165)) ([ff08037](https://github.com/QaidVoid/errand/commit/ff08037d464dafaa127f43877d386592f47f7820))
- (session) Fetch attachments only from service hosts ([#161](https://github.com/QaidVoid/errand/pull/161)) ([6d8b702](https://github.com/QaidVoid/errand/commit/6d8b702b9d1230515047ffbeafa1abec5fdae3e8))
- (session) Wake for background agent results ([aa2d0e0](https://github.com/QaidVoid/errand/commit/aa2d0e0efd90c574ab224a813ef2ba137114bb72))
- (session) Answer reads in a sleeping thread without waking it ([5da56de](https://github.com/QaidVoid/errand/commit/5da56dec486de68130894a55a44f22260ca9a406))
- (storage) Validate a resume against the storage plan ([ca07456](https://github.com/QaidVoid/errand/commit/ca0745649b72f0d7906b7d749e03db5ee81b1cb9))
- (storage) Select a pair when starting a session ([4b198b3](https://github.com/QaidVoid/errand/commit/4b198b33ad0869937ee311ce9508a5ce63bc46bc))
- (storage) Wire the plan through startup ([8fe9307](https://github.com/QaidVoid/errand/commit/8fe9307e01d7b5bfd2dc49481e71f82889a15170))
- (storage) Validate record paths ([b7b0b5c](https://github.com/QaidVoid/errand/commit/b7b0b5c1457841cf2fe5abfe441556e0dbd37b68))
- (storage) Add the system probe and host plan ([344cb5a](https://github.com/QaidVoid/errand/commit/344cb5a25c2414803458e59bd9fdb0825453b8c7))
- (storage) Add availability and placement ([bcb8be1](https://github.com/QaidVoid/errand/commit/bcb8be12c1ccfb6965cfccc7f4648afa22439141))
- (storage) Add root plan and filesystem probe seam ([e9756b6](https://github.com/QaidVoid/errand/commit/e9756b633649a4e987f7034e3ca3610c4f4173aa))
- (threads) Make remove, revive, and prune root-aware ([7ef6bb4](https://github.com/QaidVoid/errand/commit/7ef6bb4a212f6e60453971f55efd2d2c8ed25a1f))
- (threads) Validate the revived project through the plan ([c916337](https://github.com/QaidVoid/errand/commit/c9163371a870637351dc5e1bb8932c8ab10db10c))

### Fixes
- (chat) Drop a post the chat library refuses instead of retrying ([1f53146](https://github.com/QaidVoid/errand/commit/1f531463e41761a0e7ddb00b65bcb76b4035bf4d))
- (chat) Keep every split message within the length limit ([98abd44](https://github.com/QaidVoid/errand/commit/98abd44fea7342f0d57709df8624152c7e9d5e9c))
- (chat) Cut a runaway answer short instead of streaming it ([c16da3c](https://github.com/QaidVoid/errand/commit/c16da3c36bdfd6b0e5824fb841f8095bc75f983c))
- (chat) Cap long posts and let interrupt drop queued output ([28f74b7](https://github.com/QaidVoid/errand/commit/28f74b76f0472b680ec96a9b716d375bac20fad5))
- (chat) Send each message with a nonce its retries reuse ([73ec181](https://github.com/QaidVoid/errand/commit/73ec181fc61cc684dce617ec337b262cca92c4db))
- (chat) Bound chat requests and retry failed thread actions ([b3a3245](https://github.com/QaidVoid/errand/commit/b3a3245b25fc5f6077199e090470e5fe586f7c1a))
- (daemon) Wait for background agents before a restart ([4660751](https://github.com/QaidVoid/errand/commit/46607519f5943dc3420b126fd33b05aa86d25b54))
- (docs) Generate the interrupt notes from the command table ([04a25c4](https://github.com/QaidVoid/errand/commit/04a25c43ac8794885fd63ed2dc10e74b2cd1f42a))
- (fleet) Free a node slot when its session closes on its own ([158d8bb](https://github.com/QaidVoid/errand/commit/158d8bb26989e7fb3229be50615c2bc27e35ca1b))
- (fleet) Refuse unserved models before opening a thread ([41b5135](https://github.com/QaidVoid/errand/commit/41b51350e91996f42ea46f257abd79022a2648cc))
- (fleet) Count unshown events at the head, not the node ([b2c300d](https://github.com/QaidVoid/errand/commit/b2c300da44f9aedcd84b728889e43f19f1f0d42c))
- (head) Admit a session before making its thread ([8f88def](https://github.com/QaidVoid/errand/commit/8f88defbc3d6de84841dd6c032a15d01c74b796c))
- (head) Show a resumed session in a fresh thread view ([a54b788](https://github.com/QaidVoid/errand/commit/a54b78828fc19d3f8d282c9aa660284b7f61ecdf))
- (head) Stop posting link losses into every placed thread ([2a629e0](https://github.com/QaidVoid/errand/commit/2a629e049b5e3d7fa87ac035a3aff2f070566217))
- (head) Count an event shown once it reaches the thread ([be5600e](https://github.com/QaidVoid/errand/commit/be5600e4ed876967cbf0a2095fd4940414aa7754))
- (head) Keep what a thread showed, not what it received ([72a8298](https://github.com/QaidVoid/errand/commit/72a82985e43a1d9894ca026f7af4968d15e4ed5e))
- (head) Leave threads it never placed alone ([48ac04d](https://github.com/QaidVoid/errand/commit/48ac04dffa3b3e999e432802f8952f83d1c45f68))
- (head) Answer channel commands without a session ([2382be8](https://github.com/QaidVoid/errand/commit/2382be8e75650f1d556420383555c3293211cef6))
- (head) Send the resolved model to nodes ([c0609dc](https://github.com/QaidVoid/errand/commit/c0609dcc5d2cfa14345cc1a8bae10fc31c3766f9))
- (image) Start the agent only once the broker relay listens ([38f9814](https://github.com/QaidVoid/errand/commit/38f981429a173f9d59f90181b83812f47b172690))
- (incus) Put the session's own commands on the guest PATH ([d7e9efe](https://github.com/QaidVoid/errand/commit/d7e9efe03de46ac55368ab5373da7068021c371c))
- (memory) File each note under the participant it names ([d1d5295](https://github.com/QaidVoid/errand/commit/d1d52956728143769663cfdce9156df9f6e67521))
- (memory) Tell the agent personal notes are only the speaker's ([8c0210b](https://github.com/QaidVoid/errand/commit/8c0210bb03b2096de241a30de3f386318deaa8d0))
- (serve) Let a node without chat start ([6f44421](https://github.com/QaidVoid/errand/commit/6f444213ae02d588d075514c1b83e7055b46ea21))
- (session) Report daemon notices as notices, not answer text ([8200938](https://github.com/QaidVoid/errand/commit/8200938dd058cba75bbfe78d824fa4f57e4bd2e5))
- (session) Stop when disk use cannot be measured ([df2a44f](https://github.com/QaidVoid/errand/commit/df2a44f48e9370cce4a7eec1884aa0c42c497faf))

### Tests
- (config) Add storage validation matrix ([f99c943](https://github.com/QaidVoid/errand/commit/f99c943ab1022ab9ea1a741ab2bd90d6ba9d8868))
- (incus) Pin launch devices to the selected pair ([c5f9364](https://github.com/QaidVoid/errand/commit/c5f936405ca15956ad394a723ba06c4894c0c7fd))

## [0.5.1] - 2026-11-25


### Features
- (chat) Name the sandbox and versions at start and in !status ([331ea64](https://github.com/QaidVoid/errand/commit/331ea6466914585fcd57e8ba58945cb0d36829f0))
- (chat) Draw a settled turn as a card of its figures ([5e52da3](https://github.com/QaidVoid/errand/commit/5e52da379ebf978937804dbac709fc34b9862935))
- (cli) Report the version and its commit with --version ([e1199b8](https://github.com/QaidVoid/errand/commit/e1199b819bdc745f1c2765567dd448b199e527bf))
- (config) Pass kage's provider and model options through ([084e37a](https://github.com/QaidVoid/errand/commit/084e37a69fd472193a0a134f4c5585d381e58aaf))
- (daemon) Preview what !gc would collect with !gc status ([9311cc4](https://github.com/QaidVoid/errand/commit/9311cc48f017f81418fac63140599846d62c4f73))
- (session) Show elapsed time and usage in !status ([4c4268e](https://github.com/QaidVoid/errand/commit/4c4268e25cd427a3319389a38330341f5e1bf75b))
- (session) Choose the subagents' model with -sm at start ([a5cdfab](https://github.com/QaidVoid/errand/commit/a5cdfabe46ed9166c716fe8600f65d3cc0b82e26))

### Fixes
- (chat) Send a command's card without its plain words ([e1e1574](https://github.com/QaidVoid/errand/commit/e1e1574d4d80057e0ecd5e8e863149ce1d46e5ba))
- (ci) Run the image build's containers without apparmor ([800a984](https://github.com/QaidVoid/errand/commit/800a984470d02b32149da7d917a7a462a276c788))
- (ci) Clear docker's bridge filtering and legacy rules too ([8204b90](https://github.com/QaidVoid/errand/commit/8204b90c7d2e5a5a7c62e5ebb7d7093c3e4a712d))
- (ci) Clear docker off the runner before incus sets up ([392d89b](https://github.com/QaidVoid/errand/commit/392d89bb4356baf3194bc3d35066347bed0d5d26))
- (ci) Install incus with its recommended packages ([d7c42e6](https://github.com/QaidVoid/errand/commit/d7c42e6826db2699277c46d4c36e7b58892620b4))
- (daemon) Join the called-off restart message as one sentence ([2687a25](https://github.com/QaidVoid/errand/commit/2687a25dceb9d607bef59767beefda53f189d977))
- (image) Wait for the build container's network first ([79ea4e3](https://github.com/QaidVoid/errand/commit/79ea4e347f91dee5cc4ddfeefcc2810e28fd07b1))
- (session) Keep !status start and totals across a resume ([8e1f4c3](https://github.com/QaidVoid/errand/commit/8e1f4c3e8ba4529e9873940f3838f5084e7ca78c))

### Documentation
- (session) Drop the doubled redact_card doc comment ([ebfdf72](https://github.com/QaidVoid/errand/commit/ebfdf72f92bceb83670a82f06d589eb451a16f2b))

### Tests
- (session) Cover an alias named as the subagents' model ([733714a](https://github.com/QaidVoid/errand/commit/733714a06b7beb9cbd11fca10e242c98cb74893e))

### Build
- (deny) Report every advisory instead of ignoring any ([a13a1be](https://github.com/QaidVoid/errand/commit/a13a1be269b5cd5b3e5b51dd1bfa4b95d51905fb))
- (image) Publish the incus image weekly ([fb95999](https://github.com/QaidVoid/errand/commit/fb959993f6240461ed86758cc9af97488846d2bf))

## [0.5.0] - 2026-11-16


### Features
- (agent) Configure max provider retries ([f1ee51f](https://github.com/QaidVoid/errand/commit/f1ee51fa178de8c5ce1c2d6b94a51e6d005af11c))
- (chat) Stream long paragraphs in pieces cut at whitespace ([9a68234](https://github.com/QaidVoid/errand/commit/9a682346e621a350f32d2bb4a28618153019de10))
- (chat) Show answers as they are written, a paragraph at a time ([e1a3813](https://github.com/QaidVoid/errand/commit/e1a38135cbd0274b723c8878880f13a7f973a00f))
- (chat) Show reasoning live in threads, a paged card per run ([1093e72](https://github.com/QaidVoid/errand/commit/1093e724ec5f3d158d85ddbaf12a21e7964868cb))
- (chat) Turn long cards a page at a time ([34ac597](https://github.com/QaidVoid/errand/commit/34ac597dea9ca581a1580e2212175143e0801c11))
- (chat) Answer help as a card ([5373a95](https://github.com/QaidVoid/errand/commit/5373a952aa90c6fff60a43dcf975b3300390d8c2))
- (chat) Draw transcript tables as cards ([0c3e5f6](https://github.com/QaidVoid/errand/commit/0c3e5f6dd58b74c90d3d41c4415070b184bc23d0))
- (chat) Draw tool output tables as cards ([503940d](https://github.com/QaidVoid/errand/commit/503940dc1c87eb5e1cb3894f9579a1a48bf9d06f))
- (chat) Draw usage windows as a field grid ([aaf6a7e](https://github.com/QaidVoid/errand/commit/aaf6a7eac780114fc831f901d16a2b54aacc8322))
- (chat) Draw notices, status, and usage as cards ([35cd80d](https://github.com/QaidVoid/errand/commit/35cd80d37944110434446a9604f6df4680120623))
- (chat) Draw model listings as cards ([6737b8b](https://github.com/QaidVoid/errand/commit/6737b8b738415a58becf57f9155644390ef20278))
- (chat) Group the model listing under its provider ([9792457](https://github.com/QaidVoid/errand/commit/97924578fefe532fc999c0fffc200dfd27726ca2))
- (config) Make the provider connect timeout configurable ([7f6fdcd](https://github.com/QaidVoid/errand/commit/7f6fdcd4dd51efaef1cdb6fa6be136bc7885e6ef))
- (daemon) Show the host status for !status in the channel ([9046c33](https://github.com/QaidVoid/errand/commit/9046c331a2ddbb01e7eae4479ddbfdf5e6eb1655))
- (daemon) Collect cold sessions on request with !gc ([6e028dd](https://github.com/QaidVoid/errand/commit/6e028dde60fa8c41ef655f20aba1d6f9506d558f))
- (daemon) Drain and restart for maintenance ([bd3a490](https://github.com/QaidVoid/errand/commit/bd3a49093072f50760e95c3dde136a605a25221f))
- (discover) Ask providers for their models again on a cadence ([3b53d8a](https://github.com/QaidVoid/errand/commit/3b53d8ae2395754e60a9f21b8e42b6e7f455ed4e))
- (forge) Support Forgejo as a second forge ([32ea760](https://github.com/QaidVoid/errand/commit/32ea760914ac44d53d2065430b1bf4b316c51e86))
- (image) Let agents own Rust and add common build tools ([bdefbe5](https://github.com/QaidVoid/errand/commit/bdefbe59f246c1ec815204e907e8dfb2f561805c))
- (sandbox) Add the incus backend and guest image ([#115](https://github.com/QaidVoid/errand/pull/115)) ([d2a4fac](https://github.com/QaidVoid/errand/commit/d2a4fac6e78c94ecee82ca218b7a6789a70548cb))

### Fixes
- (admission) Stop ticket leaks and a second turn overwriting the live one ([#132](https://github.com/QaidVoid/errand/pull/132)) ([46c4e33](https://github.com/QaidVoid/errand/commit/46c4e33a76e6b9be94d94afe379077ed70e48a49))
- (chat) Ping whoever a notice card addresses ([afef76a](https://github.com/QaidVoid/errand/commit/afef76a909db694fc7eaec101edf6c3492f93198))
- (chat) Measure the message limit in utf-16 units as the service does ([#133](https://github.com/QaidVoid/errand/pull/133)) ([131e627](https://github.com/QaidVoid/errand/commit/131e627116a4a530819fd4464a5650640d1e514b))
- (chat) Drop outbox tasks the service refuses for good ([#131](https://github.com/QaidVoid/errand/pull/131)) ([d68a161](https://github.com/QaidVoid/errand/commit/d68a16168bb459d572d3565c42bbf19ec2fe58fb))
- (config) Refuse counted settings their width cannot hold ([#128](https://github.com/QaidVoid/errand/pull/128)) ([f04e06b](https://github.com/QaidVoid/errand/commit/f04e06b2dc488a9da5da2ca466d6e8c37e26f1e4))
- (config) Redact sandbox env values from logs and posts ([#127](https://github.com/QaidVoid/errand/pull/127)) ([4d88ea4](https://github.com/QaidVoid/errand/commit/4d88ea49e28797b5a6ac5cdb8b6be107ed35a7de))
- (daemon) Report the size a guest-emptied session held ([f2681ef](https://github.com/QaidVoid/errand/commit/f2681ef3dbeb608e52120fa04ca237d09117cdcb))
- (daemon) Shut down gracefully when the chat connection gives up ([#130](https://github.com/QaidVoid/errand/pull/130)) ([89a57c4](https://github.com/QaidVoid/errand/commit/89a57c46375b87e554e638d1a009576d7ccf4709))
- (daemon) Exit with the refusal code on a refused config ([#129](https://github.com/QaidVoid/errand/pull/129)) ([8ef45f2](https://github.com/QaidVoid/errand/commit/8ef45f28a771f8f310b9f8c27dc6708373004084))
- (docs) Escape pipes in generated table cells ([#142](https://github.com/QaidVoid/errand/pull/142)) ([1cd2a42](https://github.com/QaidVoid/errand/commit/1cd2a4274ee73ecc53b4abed1dcba9c0d6dfce3c))
- (forge) Harden validation, polling, and reloads ([a3df1b7](https://github.com/QaidVoid/errand/commit/a3df1b7f7d3a246fa485ed0901d0f534992ade17))
- (gc) Retain stopped sessions for automatic cleanup ([e721f07](https://github.com/QaidVoid/errand/commit/e721f07d80f8a55efe88d3ae704d93fab3199ed2))
- (image) Leave the old image to publish --reuse ([22c6721](https://github.com/QaidVoid/errand/commit/22c672143fca103832c056eefd5d4d3b57834c34))
- (image) Keep the golden and the alias in step ([87dfd88](https://github.com/QaidVoid/errand/commit/87dfd88ac6a9091a4ebff84e58542d906165cfc2))
- (incus) Collect sessions a guest wrote into as root ([e77a80c](https://github.com/QaidVoid/errand/commit/e77a80ca8a4159b7a4db374b4a80d6bf71eb3f9b))
- (log) Keep the cause of failed provider calls ([d41a019](https://github.com/QaidVoid/errand/commit/d41a01933795c8f1cdfc64b71d9dd306b9e41372))
- (pr) Quote a refused origin remote without its credentials ([#126](https://github.com/QaidVoid/errand/pull/126)) ([d5dd5e1](https://github.com/QaidVoid/errand/commit/d5dd5e1e1592a97b30e2390138ce107d9ca2888c))
- (serve) Post a notice that answers no message ([c69be8e](https://github.com/QaidVoid/errand/commit/c69be8e273df3b67c204fc5c6c34faceb51db427))
- (serve) Reload usage windows with the config ([0973af8](https://github.com/QaidVoid/errand/commit/0973af83722a3fe2b1784ed783505f24c8884a9c))
- (session) Label attached images by their bytes ([#141](https://github.com/QaidVoid/errand/pull/141)) ([566c187](https://github.com/QaidVoid/errand/commit/566c1873b55b50b7acea8d2330ebba175c56a6fd))
- (session) Tell the agent of a withdrawal only mid-turn ([97e70ea](https://github.com/QaidVoid/errand/commit/97e70ea7f119f6cf2dc2c3b57f1a131f4e7cb0f2))
- (web) Refuse a bind address with an octal part as ambiguous ([#134](https://github.com/QaidVoid/errand/pull/134)) ([a41f2a4](https://github.com/QaidVoid/errand/commit/a41f2a4e65baeca24b6d7413c8bfa6509606db1e))
- Paginate GitHub activity and document plugins ([9f883b7](https://github.com/QaidVoid/errand/commit/9f883b7bc4cea63933a85cf1c3ab0edd7d9e2615))

### Performance
- (provider) Ask for models and usage concurrently ([9f3baa5](https://github.com/QaidVoid/errand/commit/9f3baa5c423903faa576d9eb938d28252f7a5aa4))

### Refactoring
- (image) Split the build into host and guest steps ([b9486ab](https://github.com/QaidVoid/errand/commit/b9486ab8617f8c84e2703bde29aa9b9b608da592))

### Documentation
- Rewrite the guide and give the site its own theme ([#139](https://github.com/QaidVoid/errand/pull/139)) ([e1edfa2](https://github.com/QaidVoid/errand/commit/e1edfa203b21e6fafb7ba62d6034e9d8fbff6af2))

### Build
- Add cargo-deny policy and a CI step that enforces it ([#136](https://github.com/QaidVoid/errand/pull/136)) ([677a171](https://github.com/QaidVoid/errand/commit/677a17164b4bd25f2b3e2ca5283f5c7c877ad22a))

### Style
- (chat) Format render and threads ([bf6c4b9](https://github.com/QaidVoid/errand/commit/bf6c4b9a4e59a9f2ab8deb888e19d22c1c94b43a))
- Rewrite clause-joining semicolons as sentences ([a37908d](https://github.com/QaidVoid/errand/commit/a37908ded039e0558b7a56c4624bb06698b54d2f))

## [0.4.1] - 2026-10-31


### Features
- (images) Quote the prompt in a drawn picture's caption ([8540a5f](https://github.com/QaidVoid/errand/commit/8540a5f111876f506407ea351ae5a67b57ec8de8))
- (sandbox) Rebuild launch settings and broker routes on reload ([b0f7d78](https://github.com/QaidVoid/errand/commit/b0f7d7846986f33c3a74cb2006c07fca894a3960))
- (session) Name who started a web session in its channel post ([cac04d6](https://github.com/QaidVoid/errand/commit/cac04d6e731f10807d1786ed8066401001a16d2b))
- (session) Link a web-started session from its channel post ([8c0aee2](https://github.com/QaidVoid/errand/commit/8c0aee200d36e37c432d727c86b996d285ac2e07))
- (web) Show the agent's questions with answer buttons ([2170cc9](https://github.com/QaidVoid/errand/commit/2170cc9c094878674721f39e7301025e7132a31c))
- (web) Run home page commands without starting a session ([8432181](https://github.com/QaidVoid/errand/commit/8432181bb84a9cadb70ab849c664527d3a92223f))
- (web) Keep posted files and show pictures in place ([c9d9cd6](https://github.com/QaidVoid/errand/commit/c9d9cd6bb74ebe44a4180f36c3cac8a2a52d905b))

### Fixes
- (agent) Report the agent's exit reason over bailey's ([c2748ba](https://github.com/QaidVoid/errand/commit/c2748ba446356e7846a37c2518e57cf17f7ff6aa))
- (agent) Keep whitespace-only stream deltas ([edcd51d](https://github.com/QaidVoid/errand/commit/edcd51dc3f84845595677cd54e74dfe5bcdfe2d2))
- (broker) Tell an http localhost upstream to use 127.0.0.1 ([0d626cf](https://github.com/QaidVoid/errand/commit/0d626cfb030aa0ddd80eae5d1094ec5cf2714fd9))
- (sandbox) Write a provider kage speaks otherwise as custom ([ae81f6b](https://github.com/QaidVoid/errand/commit/ae81f6b89279ce53b37eeb977e7820edee383ace))
- (session) Show the running model and defer a mid-turn switch ([4bf5553](https://github.com/QaidVoid/errand/commit/4bf55533d34b3697842c154702b875bd62544fe0))
- (web) Show command answers, mid-turn prompts, and tool progress ([5a94c46](https://github.com/QaidVoid/errand/commit/5a94c464be898be194f47d589afcf9b130a4aa0a))

## [0.4.0] - 2026-10-29


### Features
- (broker) Refuse an unlisted host and let the owner grant it ([#107](https://github.com/QaidVoid/errand/pull/107)) ([79b6aaa](https://github.com/QaidVoid/errand/commit/79b6aaaaa28b4acc3aba955ee2a4c59a87074718))
- (broker) Hold a provider key to its header and declared calls ([#106](https://github.com/QaidVoid/errand/pull/106)) ([0458261](https://github.com/QaidVoid/errand/commit/0458261650c8dfec32bf42680f0f1a6fe66c11ed))
- (broker) Keep a receipt of every brokered provider call ([#101](https://github.com/QaidVoid/errand/pull/101)) ([31efaa5](https://github.com/QaidVoid/errand/commit/31efaa53aa13c5903e6cf95d13efbbf5c7420011))
- (chat) List models as provider/model in !model ([d8c1248](https://github.com/QaidVoid/errand/commit/d8c1248298bf0c6304ff11aa9ad40721fd51ca88))
- (commands) Add !gen-speech to read a text aloud ([35c8320](https://github.com/QaidVoid/errand/commit/35c8320a2b897727f5c21535c1a1e87dfc8491cf))
- (config) Give sessions kage's edit and music tools ([38774bd](https://github.com/QaidVoid/errand/commit/38774bd79e0903b7579a001f3433e612b9afaa28))
- (config) Give sessions kage's speech tool ([bbb9afb](https://github.com/QaidVoid/errand/commit/bbb9afbfc75e6a68c871dd7b17cadaf2b46e05c2))
- (github) Mint each session an App token in place of the PAT ([#108](https://github.com/QaidVoid/errand/pull/108)) ([7aa20df](https://github.com/QaidVoid/errand/commit/7aa20dfb2fd4fa168becdc1970a5fad407f4e975))
- (session) [breaking] Give every session a project of its own ([#110](https://github.com/QaidVoid/errand/pull/110)) ([9e95a04](https://github.com/QaidVoid/errand/commit/9e95a04b8662008e96d884153503a75b42d214c6))
- (session) Collect what a cold session left on disk ([#105](https://github.com/QaidVoid/errand/pull/105)) ([d9a4224](https://github.com/QaidVoid/errand/commit/d9a422427ac341073826d06252ca619765a68079))
- (session) Post the clips the agent makes ([773a886](https://github.com/QaidVoid/errand/commit/773a8865351b04809360cd03e03773ba22a3f3fe))
- (session) Show what a running tool call is doing ([9e1be92](https://github.com/QaidVoid/errand/commit/9e1be92b807c97f17098086a8fce32d8ea93e83b))
- (threads) Post what was said on the web in the thread ([ec52f98](https://github.com/QaidVoid/errand/commit/ec52f981a6c6a59f398dd4e5c8007fde22bbfc39))
- (web) Start from a home composer with model and command pickers ([45f0af6](https://github.com/QaidVoid/errand/commit/45f0af67b1b5ade29beff69d6f183154ec24d6d1))
- (web) Pick a session's model and complete commands ([3c467d1](https://github.com/QaidVoid/errand/commit/3c467d14c32a0b51cc04b94b36a8e90aaa32616e))
- (web) Log in with Discord to act as your own account ([56540fc](https://github.com/QaidVoid/errand/commit/56540fc40b6a25ed080fd6be813444a8b70ac825))
- Address a channel picture to whoever asked for it ([715e9b0](https://github.com/QaidVoid/errand/commit/715e9b0b777a54d3f8e7dc7a9e358945c6798dc3))
- Let !gen-image name an effort ([38323ab](https://github.com/QaidVoid/errand/commit/38323ab48c38d2c2f4c92d6c3c82032e2f3a0067))
- Add !gen-image to run one prompt on the image model ([b87e048](https://github.com/QaidVoid/errand/commit/b87e048b748a354911231a1a7036a917f3d89c75))
- Generate images and post them to the thread ([#35](https://github.com/QaidVoid/errand/pull/35)) ([4a8011c](https://github.com/QaidVoid/errand/commit/4a8011cd3668b94a72aea9dbffbd2d3ab16d4f18))

### Fixes
- (broker) Judge the dial, follow no redirect, require HTTPS ([#70](https://github.com/QaidVoid/errand/pull/70)) ([e876928](https://github.com/QaidVoid/errand/commit/e87692814c54f6f5c9ba970b62a01c1afbcbf5f6))
- (broker) Scrub the credential from what a provider answers ([#69](https://github.com/QaidVoid/errand/pull/69)) ([f108fd5](https://github.com/QaidVoid/errand/commit/f108fd5cdf48c9a05caf47c23edcab560cdb155c))
- (broker) Mint legible session secrets and scrub them by shape ([#68](https://github.com/QaidVoid/errand/pull/68)) ([c963f29](https://github.com/QaidVoid/errand/commit/c963f29c438b015f0278663aeb9e28a742275ccc))
- (broker) Give each session a broker and nonces of its own ([#67](https://github.com/QaidVoid/errand/pull/67)) ([9820a7e](https://github.com/QaidVoid/errand/commit/9820a7eae871a6877bca42de88242f55206ce38d))
- (broker) Close refusals explicitly so git retries a 407 ([e9737af](https://github.com/QaidVoid/errand/commit/e9737af6983da49cbe6096c0b23091a81675f0e3))
- (broker) Require a proxy credential on CONNECT and forwards ([#66](https://github.com/QaidVoid/errand/pull/66)) ([ea629b7](https://github.com/QaidVoid/errand/commit/ea629b73060dc55f3897a0a9d5ce697abf21e118))
- (broker) Confine provider requests to configured origins ([#58](https://github.com/QaidVoid/errand/pull/58)) ([3ae5050](https://github.com/QaidVoid/errand/commit/3ae50503b8cda8d880be7a2a1253467139ed3a31))
- (chat) Make free-text upload captions inert ([#60](https://github.com/QaidVoid/errand/pull/60)) ([c73fe66](https://github.com/QaidVoid/errand/commit/c73fe664252a800f5cd9f0b68b6a44563cd7bcef))
- (commands) Narrow the help column to leave room under 2000 ([18308eb](https://github.com/QaidVoid/errand/commit/18308eb55c599d454e8f231ea54fcdf71eaa3e9d))
- (config) Refuse a public interface that logs nobody in ([57b26d0](https://github.com/QaidVoid/errand/commit/57b26d015ef58b37665739da95ddd97f7e0cfe3f))
- (config) Reject unreachable image configurations ([#62](https://github.com/QaidVoid/errand/pull/62)) ([afdd54e](https://github.com/QaidVoid/errand/commit/afdd54e88f962dab5892a8dddb7651fbc22da136))
- (provider) Stop reading an image answer at its cap ([ebc31ba](https://github.com/QaidVoid/errand/commit/ebc31bab8e297ecfbf25c26136c5f9215d3af82d))
- (sandbox) Broker podman sessions and keep secrets off the argv ([#103](https://github.com/QaidVoid/errand/pull/103)) ([40252d6](https://github.com/QaidVoid/errand/commit/40252d68d8b94058ab48ad60c12f10c8a099932a))
- (sandbox) Say what egress allows and refuse the Azure fabric ([#98](https://github.com/QaidVoid/errand/pull/98)) ([10ed2b2](https://github.com/QaidVoid/errand/commit/10ed2b21868d80a1b96659547b0896a365477daf))
- (sandbox) Ask kage which provider ids it knows ([#64](https://github.com/QaidVoid/errand/pull/64)) ([5bcfee1](https://github.com/QaidVoid/errand/commit/5bcfee1aa455d550b84e90147b3e9fdca2a6a75a))
- (sandbox) Use the google built-in provider id ([#61](https://github.com/QaidVoid/errand/pull/61)) ([d3d67c6](https://github.com/QaidVoid/errand/commit/d3d67c6dc3f979b9cfbdbd78305e5e4407ecd508))
- (session) Report a failed prompt as a failed turn ([88d666d](https://github.com/QaidVoid/errand/commit/88d666d431a1d3d4b5da1507bde32aa435bfa8c6))
- (session) Push from a daemon-owned copy that borrows nothing ([#102](https://github.com/QaidVoid/errand/pull/102)) ([1df9f51](https://github.com/QaidVoid/errand/commit/1df9f51f5d58bd42093992f401cedb6f5efeedbe))
- (session) Bound every read of a file the agent can grow ([#100](https://github.com/QaidVoid/errand/pull/100)) ([2e6eda5](https://github.com/QaidVoid/errand/commit/2e6eda5dbd643f6fcbecc764606c46cd8616cb38))
- (session) Refuse uploads that hold a secret, floor short tokens ([#99](https://github.com/QaidVoid/errand/pull/99)) ([a061819](https://github.com/QaidVoid/errand/commit/a0618199b7e3a651f5aa1bbbb9e507232de59c1a))
- (session) Wake a stopped thread only for who may take part ([1ccb1b3](https://github.com/QaidVoid/errand/commit/1ccb1b3ab736bdd836c2f58d217ba67b63b3d368))
- (session) Fetch a song the agent could only link to ([da7cb43](https://github.com/QaidVoid/errand/commit/da7cb431b1776166dbc1c48d4dfa30c7c35f6fa3))
- (session) Tell the agent the image cap stopped its turn ([#65](https://github.com/QaidVoid/errand/pull/65)) ([746a943](https://github.com/QaidVoid/errand/commit/746a943be639a1c6c173486d737ab9a3e9d63287))
- (session) Interrupt turns that exceed the image cap ([#63](https://github.com/QaidVoid/errand/pull/63)) ([997f1ca](https://github.com/QaidVoid/errand/commit/997f1ca76727ba623982918524d8c75fb7c56c73))
- (session) Refuse symlinks when reading the agent session id ([#59](https://github.com/QaidVoid/errand/pull/59)) ([1ace712](https://github.com/QaidVoid/errand/commit/1ace712f4e70b7020bce307412a1f161a3fecce4))
- (session) Keep a session alive while a tool call runs ([65adcde](https://github.com/QaidVoid/errand/commit/65adcde9168ded3f4a01855248d0dbe7c250750e))
- (session) Name the providers a shared model id is served by ([0f48104](https://github.com/QaidVoid/errand/commit/0f481049f8e4864363236c0975784df8c6fe4fd3))
- (session) Quote the failing line when a sandbox runs out of disk ([206fc5a](https://github.com/QaidVoid/errand/commit/206fc5ae53f53e645731f706dae327251c9247cf))
- (web) Name login cookies so sibling hosts cannot set them ([ddd20b0](https://github.com/QaidVoid/errand/commit/ddd20b08953c29222ef20b10a6be609d7e34a957))
- (web) Read projects and transcripts off the async workers ([979fee3](https://github.com/QaidVoid/errand/commit/979fee3a6bb0c4d0782acf47ba2ac7392282ceec))
- (web) Ask again whether a visitor is still in the server ([d34a4ba](https://github.com/QaidVoid/errand/commit/d34a4ba876c24495fb817dead33d973dba5d2468))
- (web) Harden the interface against strangers ([012538b](https://github.com/QaidVoid/errand/commit/012538be07d2d3afb14daf767802613feece9d2a))
- (web) Show when each thing happened, not when it was replayed ([bf7b611](https://github.com/QaidVoid/errand/commit/bf7b61172515641971781c42cfc908e43c8b94ef))
- Harden transcript links, bailey XDG and late provider keys ([#109](https://github.com/QaidVoid/errand/pull/109)) ([9935da9](https://github.com/QaidVoid/errand/commit/9935da9203c5a99b1c30b0252f95b864f7d5ff9e))
- Stop the agent memory reaching argv and name kills ([759f05a](https://github.com/QaidVoid/errand/commit/759f05ad360094b8b176a6ece0bd8963b2ff854d))
- Resolve an image model to the provider that lists it ([ad61174](https://github.com/QaidVoid/errand/commit/ad611748f1297eedc1e1df0489df54245df216e5))
- Draw with the images endpoint, not a chat model ([29d046c](https://github.com/QaidVoid/errand/commit/29d046c3280d4a304c0752326ab58196ff154d27))

### Tests
- (sandbox) Check a brokered bailey session on the real tool ([#104](https://github.com/QaidVoid/errand/pull/104)) ([cef95ee](https://github.com/QaidVoid/errand/commit/cef95eee15e59c6b0c9892e69eb0e5914b6e7e69))
- Wait for the session to go idle instead of sleeping ([#111](https://github.com/QaidVoid/errand/pull/111)) ([60525a6](https://github.com/QaidVoid/errand/commit/60525a67989f49070af88e93a07a799038c35321))

## [0.3.1] - 2026-10-18


### Features
- (config) Make !file upload limit configurable ([6ae99e1](https://github.com/QaidVoid/errand/commit/6ae99e186c3689dd7c72c2ab219c42211e4107fd))

### Fixes
- (pr) Open pull requests against the forked-from repository ([86cd3fc](https://github.com/QaidVoid/errand/commit/86cd3fccd317c9ec1815f82e189f93fda9cdbf3f))
- (session) End the session task once the session ends ([#30](https://github.com/QaidVoid/errand/pull/30)) ([c3da504](https://github.com/QaidVoid/errand/commit/c3da504b6b6cd3da88e28da89e10dbaf76c5f886))
- (usage) Read kage's token totals and show tok/s ([#31](https://github.com/QaidVoid/errand/pull/31)) ([f47a0c3](https://github.com/QaidVoid/errand/commit/f47a0c31f99d7d3a43399b28764aac2410bc6860))
- (usage) Let a mapped provider bill past a spent window ([#28](https://github.com/QaidVoid/errand/pull/28)) ([880c34d](https://github.com/QaidVoid/errand/commit/880c34d3709b49ceda4df5e2b7964514ce8373e7))

## [0.3.0] - 2026-10-10


### Features
- (chat) Take discord stickers as attachments ([e442f96](https://github.com/QaidVoid/errand/commit/e442f962194863525627aea4360bc24f5bc932c1))
- (providers) Pass model sizes and broker anthropic keys ([fb97456](https://github.com/QaidVoid/errand/commit/fb97456c2ef922fc298161a9389eab7941ffcd3a))
- (providers) Honor kind for custom kage providers ([651adc5](https://github.com/QaidVoid/errand/commit/651adc5288a68a254fac0c14e8d412751d6797a5))
- Register kage plugins and leave them unbrokered by default ([92bb231](https://github.com/QaidVoid/errand/commit/92bb23127bc3cd810aa61975104089517f05ba2e))
- Run sessions on kage rpc instead of pi ([c4110ab](https://github.com/QaidVoid/errand/commit/c4110abf80c0402234d887e0bd86e341d3d113ae))

### Fixes
- (agent) Accept a resume answer without a session id ([28f78e6](https://github.com/QaidVoid/errand/commit/28f78e60c44eb7d7258e8f88d6a5d6428ef6a70c))
- (pr) Open fork pull requests against the parent ([ff9abe3](https://github.com/QaidVoid/errand/commit/ff9abe3645c8d4f60c5c90178a817c6ed0a2d5c8))
- Run unconfigured tools without asking in sessions ([f16179a](https://github.com/QaidVoid/errand/commit/f16179a876fe8b316ecde781a2cf4686244b0adf))
- Render tool commands and whole spans of agent speech ([6914dc0](https://github.com/QaidVoid/errand/commit/6914dc0de00fd5546754fe7aeb541a66ea0ea021))
- Widen the session resolver to three public resolvers ([02122a8](https://github.com/QaidVoid/errand/commit/02122a847b8bff2f7f0f4d627bacb8e2de7e061a))

### Refactoring
- (agent) Drive sessions over kage ACP at pi parity ([7402932](https://github.com/QaidVoid/errand/commit/7402932e618987b62850bfb98f0af8115ade606e))

## [0.2.5] - 2026-09-30


### Fixes
- (sandbox) Fix shell tool spawn failing ([1168577](https://github.com/QaidVoid/errand/commit/116857731ddbea465bb95e43ca92f317e52630d0))

## [0.2.4] - 2026-09-29


### Features
- Add errand skills ([b90c1c7](https://github.com/QaidVoid/errand/commit/b90c1c7a8d42e351353c91715717d910a3b7b7e2))

### Fixes
- (sandbox) Bound the broker's dial across all addresses ([ace9ba7](https://github.com/QaidVoid/errand/commit/ace9ba71f51336aeeb26543644f1ec2ffa553efd))
- (sandbox) Close the daemon's symlink-following sinks ([088ee6a](https://github.com/QaidVoid/errand/commit/088ee6a0c9235633f203ead52d6a3cbe5e9ea5c1))
- (sandbox) Point bailey user dirs at the operator home ([5f4ea77](https://github.com/QaidVoid/errand/commit/5f4ea7720bc67211a2b33bde2eb8bf96dfa47f31))
- (session) Refuse symlinks in recall and delegation answers ([6c4cafa](https://github.com/QaidVoid/errand/commit/6c4cafab783ee0f167652e3257ed88997c248721))

## [0.2.3] - 2026-09-29


### Features
- (model) List models in the channel, and answer slash commands ([c436fd2](https://github.com/QaidVoid/errand/commit/c436fd2db197da42df3c9490b0b06babe5da9a44))
- (sandbox) Grant execute on /workspace by default ([7a0e1f1](https://github.com/QaidVoid/errand/commit/7a0e1f13494a61dc5fdf4f8ded71f509d066f031))
- (usage) Let an operator re-read the usage window ([133fb67](https://github.com/QaidVoid/errand/commit/133fb6747763007a217780d893d2825a8e81d736))

### Fixes
- (model) Let a short name added later reach a running session ([ce59a96](https://github.com/QaidVoid/errand/commit/ce59a9663a7ba64990c050d23a8e9819dbe1e58b))
- (session) Resume on the configured model when a provider is gone ([8f117c6](https://github.com/QaidVoid/errand/commit/8f117c6360227a604be8c11fb8e28362ae0f16d4))

## [0.2.2] - 2026-09-24


### Features
- (chat) Drop the bars from the !usage table ([3051c91](https://github.com/QaidVoid/errand/commit/3051c9148a4b82bf22f968707c8260d3045ef271))
- (chat) Draw !usage as a bordered table with usage bars ([a46bf13](https://github.com/QaidVoid/errand/commit/a46bf13d7027e61a9b7e94eee577ff86c221186c))
- (chat) Show !usage as a table with reset times in UTC ([388f2ad](https://github.com/QaidVoid/errand/commit/388f2ad01408dd8c845dd26250ae357272f03674))
- (issues) Listen only in chosen repositories, for chosen triggers ([e772f7e](https://github.com/QaidVoid/errand/commit/e772f7eb55acc0413b5277da8c75de8c76b39070))
- (issues) Run GitHub sessions in a chat thread beside the issue ([24e6ade](https://github.com/QaidVoid/errand/commit/24e6ade6d99b8804c1519f215554d773ee3dc912))
- (issues) Start sessions from GitHub mentions and assignments ([c1f4b46](https://github.com/QaidVoid/errand/commit/c1f4b46325a51ae677c16eb85637a64e2347f8f9))
- (log) Add -v, -vv and -vvv for debug, trace and wire logs ([51642b7](https://github.com/QaidVoid/errand/commit/51642b7b10bba2c1a1a5fcadf845f2ad03932d81))
- (provider) Read several usage windows, a spent one first ([941ddac](https://github.com/QaidVoid/errand/commit/941ddac2b80a83e96fe4d1d03e5c7fcea6fb7022))
- (provider) Read usage by declared shape, or where a mapping says ([6a300f5](https://github.com/QaidVoid/errand/commit/6a300f5c49ba5edfdb91dbbc822aa1de0bbed099))
- (provider) Ask providers for their models, with per-model overrides ([01d0e64](https://github.com/QaidVoid/errand/commit/01d0e64f0b09e48becdaaee4132ab4ddb4c2028b))
- (sandbox) Forward plain http on the allowed egress ports ([ffe4c72](https://github.com/QaidVoid/errand/commit/ffe4c72d6646adceed3a4f8b7c0404e0791d07db))
- (session) Start on a fallback model when a window is spent ([e623a16](https://github.com/QaidVoid/errand/commit/e623a16193c01c2cc8476f8fb2e446b041e4cca8))
- (session) Let !pr name the repository with --repo ([e21a540](https://github.com/QaidVoid/errand/commit/e21a5401ffef65512d8fb43ceaf336f881fca92c))
- (session) Tell the agent what came of its pull request ([c2e8a9e](https://github.com/QaidVoid/errand/commit/c2e8a9e99dfd23cc4fb5f5ba80e4749a91a21d30))
- (session) Suggest diskTmp when a session runs out of scratch ([1f1b02b](https://github.com/QaidVoid/errand/commit/1f1b02b7d2f807011fa360a08973ddcb0d036566))

### Fixes
- (agent) Forward the provider's error to chat and the log ([678b0ea](https://github.com/QaidVoid/errand/commit/678b0ea5c3872316e41e4f243101299e09e908b5))
- (chat) Write a GitHub login bare where it cannot be mentioned ([61a1b61](https://github.com/QaidVoid/errand/commit/61a1b61ed550ee344d971b23f7bf20d2d845e6e6))
- (issues) Post only what a turn came to on the issue ([1262828](https://github.com/QaidVoid/errand/commit/126282840a9ede72b3bfab5e6dfc67e53edcb30d))
- (issues) Skip notifications with nothing new since the start ([da04669](https://github.com/QaidVoid/errand/commit/da046695b46821de0039b6e8a7ec4618f46957e1))
- (sandbox) Tell a name that does not resolve from an internal one ([5d61aaf](https://github.com/QaidVoid/errand/commit/5d61aafbbe61bce145b139a5fa03bbe87d693b61))
- (sandbox) Give podman sessions the providers and extensions ([6956e65](https://github.com/QaidVoid/errand/commit/6956e6553e30d7db08510ff84a3ab140edfe92ee))
- (sandbox) Keep every provider's real key out of a brokered session ([c9144c7](https://github.com/QaidVoid/errand/commit/c9144c7ae45ba3528a6f0050f7575acaeda6be48))
- (sandbox) Give every provider its key when egress is not brokered ([937468a](https://github.com/QaidVoid/errand/commit/937468ace316d51d185d10e3afbb066839a39048))
- (sandbox) Lay model entries over the agent's built-in definitions ([07b1269](https://github.com/QaidVoid/errand/commit/07b1269fa1c4f95ecd38d7b156ddd7e294cf9114))
- (sandbox) Honor tmpSize, shmSize and diskTmp under podman ([7979aad](https://github.com/QaidVoid/errand/commit/7979aadb080dc4b4c4a56f2148cd09dc74b72b0d))
- (sandbox) Start each launch on an empty disk-backed /tmp ([971192b](https://github.com/QaidVoid/errand/commit/971192b3e729144d6070dadef7a1f76e47b8885a))
- (sandbox) Bound broker lookups and dials ([6ec654a](https://github.com/QaidVoid/errand/commit/6ec654af1ca7ca244e692f5f2874b0af6d7e8620))
- (serve) Meter every z.ai provider, not only the default ([88b8627](https://github.com/QaidVoid/errand/commit/88b86277b4c33b5dd5cfab6532cb2d632978d860))
- (serve) Broker built-in providers from the host's model store ([55177d0](https://github.com/QaidVoid/errand/commit/55177d050aca775c995706ae1b55ce09bac36cc3))
- (session) Name a repository by its directory, not its GitHub name ([9f9031e](https://github.com/QaidVoid/errand/commit/9f9031eaab3d30fc3eaf5196b0dc3e654532bba6))
- (session) Find a repository cloned below the top of the session ([8874abe](https://github.com/QaidVoid/errand/commit/8874abe36bd4cc6832967eefc8b26e398e356e95))
- (session) Announce a model switch only once the agent takes it ([075576e](https://github.com/QaidVoid/errand/commit/075576edcf36f1d9cbf6b5546d6929934b143125))

## [0.2.1] - 2026-09-21


### Features
- (agent) Load pi extensions in the sandbox, and providers they register ([816bbeb](https://github.com/QaidVoid/errand/commit/816bbeb1287276f9996ce37b3138cb38bd2e1978))
- (memory) Let the agent recall older facts on demand ([a69829f](https://github.com/QaidVoid/errand/commit/a69829fba204c4be746b7d77d6d54793ffd5c36e))
- (sandbox) Let a session's /tmp be backed by disk ([72dd7ab](https://github.com/QaidVoid/errand/commit/72dd7ab5d16874af0962b2dcaf96cbc8bdd6e871))
- (sandbox) Make the private /tmp and /dev/shm sizes configurable ([011697b](https://github.com/QaidVoid/errand/commit/011697b84e93ac76edb7d4e481db740e791324eb))
- (session) Say a resource-limited session can be continued ([e290a1c](https://github.com/QaidVoid/errand/commit/e290a1ca24abb0bebcf18429343de961111c0be2))

### Fixes
- (memory) Tell the agent its recall is in the prompt, not the files ([979c221](https://github.com/QaidVoid/errand/commit/979c221eed389a7a034a5716638529b549202181))
- (session) Start a bare model on the provider that serves it ([65c094b](https://github.com/QaidVoid/errand/commit/65c094b0d982a73d4d071e657e2da9eba2dfb515))
- (session) Name the sandbox scratch limits on ENOSPC ([0a77725](https://github.com/QaidVoid/errand/commit/0a77725d39e2f81c4644e6476e1dd13955d33baa))
- (session) Retry a dropped attachment fetch and say why it failed ([10766eb](https://github.com/QaidVoid/errand/commit/10766eb9011300edefcff2772822fee1c7b5bd9f))

## [0.2.0] - 2026-09-18


### Features
- (chat) Name the model on the opening line and every done ([29ca800](https://github.com/QaidVoid/errand/commit/29ca800335790d6876174d31ab0bcb9d2bd3b8d4))
- (chat) Group what a turn took and what it spent ([e5ffd5d](https://github.com/QaidVoid/errand/commit/e5ffd5d5f9a0340a3fe39747af63d5a5ef55678c))
- (config) [breaking] Describe every provider in one place ([d87057a](https://github.com/QaidVoid/errand/commit/d87057adea9fbf83c96b4ed5d8dc13672be7a031))
- (provider) Let a model say how hard it thinks ([cf8f505](https://github.com/QaidVoid/errand/commit/cf8f505bb340a3818ed094216808c457ba15160b))
- (session) Make the model listing something to type back ([c0e31a9](https://github.com/QaidVoid/errand/commit/c0e31a91800009f79beaf9f3a39111e53178d520))
- (session) Say how long a turn waited and how long it took ([6c6459e](https://github.com/QaidVoid/errand/commit/6c6459eef74adb3eac08ea78627ceda8d5b8d7dd))

### Fixes
- (config) Let the configured model name its provider ([5700e87](https://github.com/QaidVoid/errand/commit/5700e877b6d488a66aaeb77f626cd52ffe67c4db))
- (config) Report the search that actually happened ([990d6c5](https://github.com/QaidVoid/errand/commit/990d6c56c0101409e8e76a407bcb1a8f415c1fa3))
- (daemon) Answer where the question was asked, not the channel ([4d9da77](https://github.com/QaidVoid/errand/commit/4d9da77dc296ca6c9dcd5735a1e111375d0a8f84))
- (pr) Open a pull request on the bot's own repository ([a447f6f](https://github.com/QaidVoid/errand/commit/a447f6fd88a593ce8216da4cbbfa1a0f79568d73))
- (provider) Skip a malformed model store entry, not the daemon ([d6c8f89](https://github.com/QaidVoid/errand/commit/d6c8f8948fcf42ce08901545122976bece048300))
- (session) Report the model a switch set, not the last turn's ([01fef5d](https://github.com/QaidVoid/errand/commit/01fef5da3c2e0d6dabc552aa96a7c686cb8d7dc1))
- (session) Say a thinking level apart from the model name ([15cfb74](https://github.com/QaidVoid/errand/commit/15cfb74277c4926923fe3c79c97c9adee0589603))
- (session) Match an aliased model without its level ([129251b](https://github.com/QaidVoid/errand/commit/129251b379ac4d0d166403f149cc0cce5564a3fc))
- (session) Let a switch name a model on any configured provider ([c280f8d](https://github.com/QaidVoid/errand/commit/c280f8d29c59e0e483279d86adf643258339bfd2))

### Build
- Let vitepress put the site where cloudflare looks ([e86c7b3](https://github.com/QaidVoid/errand/commit/e86c7b3389ed6dce6037214dc3b58e74e65e0d6c))
