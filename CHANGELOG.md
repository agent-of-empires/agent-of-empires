# Changelog

All notable changes to Agent of Empires will be documented in this file.

The format follows [Conventional Commits](https://www.conventionalcommits.org/).

## [1.30.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.30.0) - 2026-12-18


### Bug Fixes

- **serve:** Keep AoE up when restart hits a held or invalid lock in [#7079](https://github.com/agent-of-empires/agent-of-empires/pull/7079) by [@njbrake](https://github.com/njbrake) ([`2e18019`](https://github.com/agent-of-empires/agent-of-empires/commit/2e180192642b929c6befb14e0cdafe99e6d900a6))
- **web:** Load the swatch of a theme whose name holds a newline in [#7117](https://github.com/agent-of-empires/agent-of-empires/pull/7117) by [@klubrake](https://github.com/klubrake) ([`635e770`](https://github.com/agent-of-empires/agent-of-empires/commit/635e77023a5f3844f730cbbc90bb365641ac0b28))
- **status:** Keep Claude running during background or long work in [#7089](https://github.com/agent-of-empires/agent-of-empires/pull/7089) by [@njbrake](https://github.com/njbrake) ([`147b81e`](https://github.com/agent-of-empires/agent-of-empires/commit/147b81e705f6c66f93bcb81ae14b2944c3043039))
- **process:** Close a tool whose helper outlives it in [#7134](https://github.com/agent-of-empires/agent-of-empires/pull/7134) by [@njbrake](https://github.com/njbrake) ([`dca642b`](https://github.com/agent-of-empires/agent-of-empires/commit/dca642b00ca022c29530ca4e346f5425e34416d3))
- Report deferred sandbox migrations in [#6090](https://github.com/agent-of-empires/agent-of-empires/pull/6090) by [@iyuzhang](https://github.com/iyuzhang) ([`14af062`](https://github.com/agent-of-empires/agent-of-empires/commit/14af06212451ec66ca4eac01f875092315129888))
- **acp:** Keep the conversation when switching to structured view in [#7090](https://github.com/agent-of-empires/agent-of-empires/pull/7090) by [@njbrake](https://github.com/njbrake) ([`adeb616`](https://github.com/agent-of-empires/agent-of-empires/commit/adeb616ff95de68f0ae711d225ef27a460b7a722))
- **web:** Don't ask for a token when a 401 is cut off mid-read in [#7140](https://github.com/agent-of-empires/agent-of-empires/pull/7140) by [@njbrake](https://github.com/njbrake) ([`096bf5e`](https://github.com/agent-of-empires/agent-of-empires/commit/096bf5e8f7129986a961efa17e58a6dcff1b4a59))
- **web:** Remove a v1.28.0 draft only if the Compose sheet opened with it in [#7153](https://github.com/agent-of-empires/agent-of-empires/pull/7153) by [@klubrake](https://github.com/klubrake) ([`e84ef00`](https://github.com/agent-of-empires/agent-of-empires/commit/e84ef00d6be5328d08366584b5b96ba46e41f324))
- **tui:** Open live send after a request error in [#6535](https://github.com/agent-of-empires/agent-of-empires/pull/6535) by [@a81x](https://github.com/a81x) ([`3aa02c0`](https://github.com/agent-of-empires/agent-of-empires/commit/3aa02c0d4ebbf28269eca38ccba60f2b04f1b812))
- **containers:** Reap orphaned processes in sandboxes in [#7135](https://github.com/agent-of-empires/agent-of-empires/pull/7135) by [@njbrake](https://github.com/njbrake) ([`2718a9b`](https://github.com/agent-of-empires/agent-of-empires/commit/2718a9bb3247b8bfd44943a7c0f1f98ddaca8c07))
- **status:** Accept a status hook only from the pane's own agent in [#7082](https://github.com/agent-of-empires/agent-of-empires/pull/7082) by [@njbrake](https://github.com/njbrake) ([`8498b75`](https://github.com/agent-of-empires/agent-of-empires/commit/8498b751c73aa08507ae994b2be6f5a44188bcfa))
- **status:** Read Claude's setup screens as waiting, not as its prompt in [#7156](https://github.com/agent-of-empires/agent-of-empires/pull/7156) by [@njbrake](https://github.com/njbrake) ([`4fac38a`](https://github.com/agent-of-empires/agent-of-empires/commit/4fac38afa434d5c5eb50b2b21fa5b18337acb4c8))
- **web:** One Profile Create or rename at a time, saying why it failed in [#7118](https://github.com/agent-of-empires/agent-of-empires/pull/7118) by [@klubrake](https://github.com/klubrake) ([`dc4e6d1`](https://github.com/agent-of-empires/agent-of-empires/commit/dc4e6d1d9e6fc5af19b33ea5cac8c76822effbb6))
- Keep phone notifications in order, on the right devices and as muted in [#7245](https://github.com/agent-of-empires/agent-of-empires/pull/7245) by [@njbrake](https://github.com/njbrake) ([`30d2191`](https://github.com/agent-of-empires/agent-of-empires/commit/30d2191db4fba56eaf394601446fc24f05d5bf1b))
- **web:** Small fixes for plugin pages, their tabs and Home panes in [#7246](https://github.com/agent-of-empires/agent-of-empires/pull/7246) by [@njbrake](https://github.com/njbrake) ([`94c5341`](https://github.com/agent-of-empires/agent-of-empires/commit/94c534111fe91ccfcaddf22490f7639e261af175))
- **sandbox:** Create the container without an init when the runtime refuses --init in [#7265](https://github.com/agent-of-empires/agent-of-empires/pull/7265) by [@njbrake](https://github.com/njbrake) ([`900e2b1`](https://github.com/agent-of-empires/agent-of-empires/commit/900e2b16568d43627a6475450d28db0582564ad6))
- Small fixes to the companion extension offer in [#7249](https://github.com/agent-of-empires/agent-of-empires/pull/7249) by [@njbrake](https://github.com/njbrake) ([`a74d78d`](https://github.com/agent-of-empires/agent-of-empires/commit/a74d78d4978340905071fc949f79edb75ebbc2d6))
- **web:** Keep the keyboard closed when a tap opens a link in [#7236](https://github.com/agent-of-empires/agent-of-empires/pull/7236) by [@njbrake](https://github.com/njbrake) ([`0b01302`](https://github.com/agent-of-empires/agent-of-empires/commit/0b013025bc6147fc2026d89536ae7ceb0123c217))
- **web:** Give red messages a solid background in [#7272](https://github.com/agent-of-empires/agent-of-empires/pull/7272) by [@njbrake](https://github.com/njbrake) ([`1c90138`](https://github.com/agent-of-empires/agent-of-empires/commit/1c901382d55bf5d51d62f19008093caa7eafd2e3))
- **web:** Reconnect dashboard when the app resumes in [#7268](https://github.com/agent-of-empires/agent-of-empires/pull/7268) by [@athal7](https://github.com/athal7) ([`4618019`](https://github.com/agent-of-empires/agent-of-empires/commit/46180193315dcd785d1f58eca572bfaf8ddd452c))
- **aoe-agent:** Persist turn context across errors in [#7283](https://github.com/agent-of-empires/agent-of-empires/pull/7283) by [@athal7](https://github.com/athal7) ([`0e9979e`](https://github.com/agent-of-empires/agent-of-empires/commit/0e9979e11f62390a64087b89b9e9153e706dca49))
- **web:** Keep a pending focus request until the terminal is visible in [#7287](https://github.com/agent-of-empires/agent-of-empires/pull/7287) by [@njbrake](https://github.com/njbrake) ([`87aa0ae`](https://github.com/agent-of-empires/agent-of-empires/commit/87aa0ae5aaa190d603ede7a55723b00656276b4e))
- **ci:** Publish only current featured pins and show failed plugins in [#7285](https://github.com/agent-of-empires/agent-of-empires/pull/7285) by [@njbrake](https://github.com/njbrake) ([`6275f52`](https://github.com/agent-of-empires/agent-of-empires/commit/6275f521a0fd22a4e55fd0e2593664cde6af1a70))
- **web:** Open the link of a tapped notification on iOS in [#7290](https://github.com/agent-of-empires/agent-of-empires/pull/7290) by [@njbrake](https://github.com/njbrake) ([`1afd7eb`](https://github.com/agent-of-empires/agent-of-empires/commit/1afd7eb0be556c98445f8433992790a979130f3e))
- **web:** Keep a failed send, and show a lost connection as a card in [#7099](https://github.com/agent-of-empires/agent-of-empires/pull/7099) by [@klubrake](https://github.com/klubrake) ([`63c70b1`](https://github.com/agent-of-empires/agent-of-empires/commit/63c70b1afa1c5e103a9cc9cb50685f4639caf3aa))
- **settings:** Keep plugin mutes another window saved in [#7294](https://github.com/agent-of-empires/agent-of-empires/pull/7294) by [@njbrake](https://github.com/njbrake) ([`bdd325a`](https://github.com/agent-of-empires/agent-of-empires/commit/bdd325ad20d05d863f3879ae11dd2a0b706208a7))
- **web:** Move v1.28.0 Compose drafts to the new key on page load in [#7270](https://github.com/agent-of-empires/agent-of-empires/pull/7270) by [@klubrake](https://github.com/klubrake) ([`acbd9bd`](https://github.com/agent-of-empires/agent-of-empires/commit/acbd9bd9124262dd7154b04090381851b7046323))
- **web:** End a plugin page where the phone's keyboard starts in [#7318](https://github.com/agent-of-empires/agent-of-empires/pull/7318) by [@njbrake](https://github.com/njbrake) ([`1ad836a`](https://github.com/agent-of-empires/agent-of-empires/commit/1ad836a588342e3afc6d40048fdafb8cef52c66e))
- **web:** Keep another tab's draft when a refused send comes back in [#7316](https://github.com/agent-of-empires/agent-of-empires/pull/7316) by [@klubrake](https://github.com/klubrake) ([`4a36a58`](https://github.com/agent-of-empires/agent-of-empires/commit/4a36a58da88f2ff2d772a701901eccf8dc24b5bd))
- **web:** Show a plugin page's row count as an accent badge in [#7329](https://github.com/agent-of-empires/agent-of-empires/pull/7329) by [@njbrake](https://github.com/njbrake) ([`1375a72`](https://github.com/agent-of-empires/agent-of-empires/commit/1375a7259279dc1a32fd1e5a0b93451f269564ad))
- **tui:** End live mode when a shell has replaced the agent in [#7300](https://github.com/agent-of-empires/agent-of-empires/pull/7300) by [@njbrake](https://github.com/njbrake) ([`bcc1541`](https://github.com/agent-of-empires/agent-of-empires/commit/bcc154188b7b199986975aac8b6e7a821e00ae2d))
- **cli:** Pick the agent from the command's program, not its arguments in [#7292](https://github.com/agent-of-empires/agent-of-empires/pull/7292) by [@njbrake](https://github.com/njbrake) ([`86c4f4a`](https://github.com/agent-of-empires/agent-of-empires/commit/86c4f4afe172fc21a4741a43d4bb440d0f206502))
- **status:** Fix antigravity pane detection and mode line in [#7240](https://github.com/agent-of-empires/agent-of-empires/pull/7240) by [@grepsedawk](https://github.com/grepsedawk) ([`c25504a`](https://github.com/agent-of-empires/agent-of-empires/commit/c25504a600db27d39435d3e1984a336ad35d34d5))
- **git:** Keep a moved worktree's .git pointer relative in [#7330](https://github.com/agent-of-empires/agent-of-empires/pull/7330) by [@njbrake](https://github.com/njbrake) ([`0d586ee`](https://github.com/agent-of-empires/agent-of-empires/commit/0d586eea5d4b1e97506438211e0bbd0ce946c6b9))
- **web:** Keep focus on Settings Back across the phone breakpoint in [#7339](https://github.com/agent-of-empires/agent-of-empires/pull/7339) by [@njbrake](https://github.com/njbrake) ([`bcf5604`](https://github.com/agent-of-empires/agent-of-empires/commit/bcf560467c7a394386170446aacde458669641d4))
- Rank a pushed Idle move by the Daemon's last_idle_at in [#7369](https://github.com/agent-of-empires/agent-of-empires/pull/7369) by [@njbrake](https://github.com/njbrake) ([`5e955df`](https://github.com/agent-of-empires/agent-of-empires/commit/5e955df329c466d877c08e15583da26d8bfa9e1d))
- **web:** Keep keyboard focus when a queued prompt or Clear leaves in [#7338](https://github.com/agent-of-empires/agent-of-empires/pull/7338) by [@njbrake](https://github.com/njbrake) ([`7a02df8`](https://github.com/agent-of-empires/agent-of-empires/commit/7a02df84eb252f2f50e728ae93a390eae33e747a))
- **web:** Keep the header's +N clear of the terminal button beside a wide sidebar in [#7341](https://github.com/agent-of-empires/agent-of-empires/pull/7341) by [@njbrake](https://github.com/njbrake) ([`827bdef`](https://github.com/agent-of-empires/agent-of-empires/commit/827bdef0c1c27a7780391c680c98719f06af9fd2))
- **sandbox:** Flush the copied agent config tree once, not per file in [#7374](https://github.com/agent-of-empires/agent-of-empires/pull/7374) by [@lumpenop](https://github.com/lumpenop) ([`a289a90`](https://github.com/agent-of-empires/agent-of-empires/commit/a289a90a7e74ebd3b2d01b01fa87c6df5f5c63c9))


### Features

- **web:** Open a plugin page's split view with the session it opens in [#7046](https://github.com/agent-of-empires/agent-of-empires/pull/7046) by [@njbrake](https://github.com/njbrake) ([`ba0670b`](https://github.com/agent-of-empires/agent-of-empires/commit/ba0670b266a2333c12f9a82844530c2c6e48cc3d))
- **plugin-api:** Let a pane turn be recorded as transcript in [#6812](https://github.com/agent-of-empires/agent-of-empires/pull/6812) by [@athal7](https://github.com/athal7) ([`3aae3b9`](https://github.com/agent-of-empires/agent-of-empires/commit/3aae3b9949650c604ab04c417d44049deddf57d5))
- **aoe-agent:** Add an Edit tool, turn history, and Skill access in [#6938](https://github.com/agent-of-empires/agent-of-empires/pull/6938) by [@athal7](https://github.com/athal7) ([`47ba6aa`](https://github.com/agent-of-empires/agent-of-empires/commit/47ba6aa7d7282730c529580aa007e9a8a5488a4e))
- **plugin:** Let a plugin page play embedded video and audio in [#7123](https://github.com/agent-of-empires/agent-of-empires/pull/7123) by [@njbrake](https://github.com/njbrake) ([`9ba77d3`](https://github.com/agent-of-empires/agent-of-empires/commit/9ba77d3af6eeccb90fc096bc8c8df7d4e1ab3ea3))
- **plugin:** Let a home pane's title link to a page in [#7124](https://github.com/agent-of-empires/agent-of-empires/pull/7124) by [@njbrake](https://github.com/njbrake) ([`f3e3065`](https://github.com/agent-of-empires/agent-of-empires/commit/f3e3065ecfea249dd12b7c37ab76c0a6487de697))
- **plugin-api:** Let a plugin say its one-shot flag takes the prompt in [#7072](https://github.com/agent-of-empires/agent-of-empires/pull/7072) by [@njbrake](https://github.com/njbrake) ([`9f35ab2`](https://github.com/agent-of-empires/agent-of-empires/commit/9f35ab23568deeb682dece5984e905291582b968))
- **web:** Let a plugin page put tabs in the header and a count on its row in [#7122](https://github.com/agent-of-empires/agent-of-empires/pull/7122) by [@njbrake](https://github.com/njbrake) ([`e4ec74b`](https://github.com/agent-of-empires/agent-of-empires/commit/e4ec74bf55c0883c6bde299d8d03971ef2b03442))
- **web:** Switch the terminal debug overlay on from settings in [#6837](https://github.com/agent-of-empires/agent-of-empires/pull/6837) by [@njbrake](https://github.com/njbrake) ([`98f1fa4`](https://github.com/agent-of-empires/agent-of-empires/commit/98f1fa400765c4fa708aa36dd41baa502970d9f8))
- **plugins:** Let a plugin page ask its worker for data in [#7154](https://github.com/agent-of-empires/agent-of-empires/pull/7154) by [@njbrake](https://github.com/njbrake) ([`b38a56f`](https://github.com/agent-of-empires/agent-of-empires/commit/b38a56ffb89c8502a6293f18d176dc430c2dbfa2))
- **acp:** Declare the MCP title separator on the agent profile in [#7075](https://github.com/agent-of-empires/agent-of-empires/pull/7075) by [@cwrau](https://github.com/cwrau) ([`2148ee6`](https://github.com/agent-of-empires/agent-of-empires/commit/2148ee6c1a7dd5272a566f4f7482ee2133f6906f))
- **plugin-api:** Hide a plugin page while its setting is off in [#7047](https://github.com/agent-of-empires/agent-of-empires/pull/7047) by [@njbrake](https://github.com/njbrake) ([`d0923a4`](https://github.com/agent-of-empires/agent-of-empires/commit/d0923a48bcc844ed08e8086f922abcbf616224a8))
- **plugin:** Let a plugin notification reach the user's phone in [#7157](https://github.com/agent-of-empires/agent-of-empires/pull/7157) by [@njbrake](https://github.com/njbrake) ([`ea54e47`](https://github.com/agent-of-empires/agent-of-empires/commit/ea54e478a6fedd62e30a40761bbcebe6a034194a))
- **plugin:** Let a plugin page show a video full screen in [#7185](https://github.com/agent-of-empires/agent-of-empires/pull/7185) by [@njbrake](https://github.com/njbrake) ([`888359a`](https://github.com/agent-of-empires/agent-of-empires/commit/888359aaae147e4c854522c506aae6be849542e7))
- **plugin-api:** Declare session_name_flag and oneshot_cheap_model in [#7291](https://github.com/agent-of-empires/agent-of-empires/pull/7291) by [@Seluj78](https://github.com/Seluj78) ([`9384948`](https://github.com/agent-of-empires/agent-of-empires/commit/9384948eef7051e73f5978b01b945a2a3f44dc98))
- **acp:** Prefer the first free failover account in [#7109](https://github.com/agent-of-empires/agent-of-empires/pull/7109) by [@cwrau](https://github.com/cwrau) ([`bf6c559`](https://github.com/agent-of-empires/agent-of-empires/commit/bf6c559889089a6e62058605f2348b881c945727))
- **acp:** Restore subagent children on session/load, nest them in the list in [#7293](https://github.com/agent-of-empires/agent-of-empires/pull/7293) by [@Seluj78](https://github.com/Seluj78) ([`cc4f420`](https://github.com/agent-of-empires/agent-of-empires/commit/cc4f4208e4a01d0b2a742a436995782a2efcf012))
- **sessions:** Report a plugin-fed pane transcript on the surface in [#6820](https://github.com/agent-of-empires/agent-of-empires/pull/6820) by [@athal7](https://github.com/athal7) ([`342d621`](https://github.com/agent-of-empires/agent-of-empires/commit/342d6214e766067b187a945d8fcab8849ed72a04))
- **mcp:** Let plugin tools ask the calling session's user in [#6921](https://github.com/agent-of-empires/agent-of-empires/pull/6921) by [@cwrau](https://github.com/cwrau) ([`0e947d9`](https://github.com/agent-of-empires/agent-of-empires/commit/0e947d91887efd6ded5ac094e77de62403dd5e40))
- **web:** Left-align Settings pages and split titled sections at 1440px in [#7315](https://github.com/agent-of-empires/agent-of-empires/pull/7315) by [@klubrake](https://github.com/klubrake) ([`71721c3`](https://github.com/agent-of-empires/agent-of-empires/commit/71721c36b494c6a335e1f0ba48b0f84caf74f1ce))
- **push:** Target session notifications to the active device in [#7311](https://github.com/agent-of-empires/agent-of-empires/pull/7311) by [@athal7](https://github.com/athal7) ([`1d846e2`](https://github.com/agent-of-empires/agent-of-empires/commit/1d846e29e1120de41c72c014f30a4a79f3c73d9b))
- **plugins:** Pin plugin-desks 0.2.0 in featured.toml in [#7383](https://github.com/agent-of-empires/agent-of-empires/pull/7383) by [@njbrake](https://github.com/njbrake) ([`962ac3b`](https://github.com/agent-of-empires/agent-of-empires/commit/962ac3b313703ead41d91952944dd8f59abfae7b))


### Performance

- **acp:** Stop history pages scanning back through long message runs in [#7096](https://github.com/agent-of-empires/agent-of-empires/pull/7096) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`ad2c074`](https://github.com/agent-of-empires/agent-of-empires/commit/ad2c074071c2f85c446c9049e3a387c9e479b09d))
- **acp:** Skip the boot-head replay once another caller has applied the seed in [#7313](https://github.com/agent-of-empires/agent-of-empires/pull/7313) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`7c4896b`](https://github.com/agent-of-empires/agent-of-empires/commit/7c4896b6a2e96455ce91818f6e1359c9af5ea628))
- **acp:** Cap settled prompt receipts at 1,000 per Session in [#7322](https://github.com/agent-of-empires/agent-of-empires/pull/7322) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`3b0b10e`](https://github.com/agent-of-empires/agent-of-empires/commit/3b0b10ee82fce0f0e2a67d5e93c22d5b54e8aed0))
- **tui:** Halve the sandbox image poll's Daemon requests by reusing one client in [#7326](https://github.com/agent-of-empires/agent-of-empires/pull/7326) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`cfd88b9`](https://github.com/agent-of-empires/agent-of-empires/commit/cfd88b93401f1f23fc3faa57783b4edcef8bec49))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.29.0...v1.30.0

## [1.29.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.29.0) - 2026-12-16


### Bug Fixes

- **web:** Raise the Profile override hooks badge to 7:1 contrast in [#6849](https://github.com/agent-of-empires/agent-of-empires/pull/6849) by [@klubrake](https://github.com/klubrake) ([`5b75aef`](https://github.com/agent-of-empires/agent-of-empires/commit/5b75aefb3c519d8f717296053e8e31eb199eb36e))
- **web:** Keep plugin page frames hidden until they load in [#6893](https://github.com/agent-of-empires/agent-of-empires/pull/6893) by [@njbrake](https://github.com/njbrake) ([`1d18a1a`](https://github.com/agent-of-empires/agent-of-empires/commit/1d18a1acd34840a314d7ba35e56ed63cbbde68a5))
- **cli:** Route Terminal session stop through the Daemon in [#6619](https://github.com/agent-of-empires/agent-of-empires/pull/6619) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e147780`](https://github.com/agent-of-empires/agent-of-empires/commit/e14778014f091c71449e394c533c2b386e3e58e9))
- **tui:** Let skill view scroll to the last line of a long SKILL.md in [#6859](https://github.com/agent-of-empires/agent-of-empires/pull/6859) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`c50a4f8`](https://github.com/agent-of-empires/agent-of-empires/commit/c50a4f8dfbc36ca9be0b47e58c317cd8654a9e93))
- **web:** Keep the iPhone app full height when iOS shortens its window in [#6901](https://github.com/agent-of-empires/agent-of-empires/pull/6901) by [@njbrake](https://github.com/njbrake) ([`26e8655`](https://github.com/agent-of-empires/agent-of-empires/commit/26e86553d25a8f14f3d7f6717fd8d39a0a6b8d1e))
- **omp:** Send only new startup turns on restart in [#6843](https://github.com/agent-of-empires/agent-of-empires/pull/6843) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`2ac5dd1`](https://github.com/agent-of-empires/agent-of-empires/commit/2ac5dd141735eb73b1deadc47a198f8474de4fc8))
- **web:** Wrap the Settings profile picker row on a phone in [#6850](https://github.com/agent-of-empires/agent-of-empires/pull/6850) by [@klubrake](https://github.com/klubrake) ([`de5497f`](https://github.com/agent-of-empires/agent-of-empires/commit/de5497fbd3ea131b60d683cb6b218d7868b6e410))
- **web:** Name a missing suggestion Project link in [#6886](https://github.com/agent-of-empires/agent-of-empires/pull/6886) by [@athal7](https://github.com/athal7) ([`5b15828`](https://github.com/agent-of-empires/agent-of-empires/commit/5b158288ec51231d768cf0575b6307e9a8634425))
- **web:** Let composer footer buttons use the full width and wrap actions below in [#6755](https://github.com/agent-of-empires/agent-of-empires/pull/6755) by [@cwrau](https://github.com/cwrau) ([`1247bcd`](https://github.com/agent-of-empires/agent-of-empires/commit/1247bcd80addbd9faee35ec4bd2ae952db3e7525))
- **web:** Preselect scratch when adding from the Scratch group header in [#6779](https://github.com/agent-of-empires/agent-of-empires/pull/6779) by [@cwrau](https://github.com/cwrau) ([`035daee`](https://github.com/agent-of-empires/agent-of-empires/commit/035daeed67a8c50761b29bc4109693fd01dede4a))
- **web:** Read a free-text highlight within its own option list in [#6773](https://github.com/agent-of-empires/agent-of-empires/pull/6773) by [@klubrake](https://github.com/klubrake) ([`238c932`](https://github.com/agent-of-empires/agent-of-empires/commit/238c9328c0ff18ab96687e902c8c7d2794f5cdce))
- **acp:** Stop warning that pi cannot take MCP servers in [#6764](https://github.com/agent-of-empires/agent-of-empires/pull/6764) by [@cwrau](https://github.com/cwrau) ([`4bb7e7b`](https://github.com/agent-of-empires/agent-of-empires/commit/4bb7e7bd61cf12fc6a58e3760cd3118ad59a2bff))
- **mcp:** Record the creating session on a stored first prompt by [@cwrau](https://github.com/cwrau) ([`e229d29`](https://github.com/agent-of-empires/agent-of-empires/commit/e229d2966f09de2509eec0539d83e0e667dc4f1e))
- **web:** Leave the new session Group empty unless a group is chosen in [#6760](https://github.com/agent-of-empires/agent-of-empires/pull/6760) by [@cwrau](https://github.com/cwrau) ([`bc1577f`](https://github.com/agent-of-empires/agent-of-empires/commit/bc1577fca0b5afe7d027622251160e114fc94b48))
- **sessions:** Accept the bundled aoe-agent in a structured create in [#6749](https://github.com/agent-of-empires/agent-of-empires/pull/6749) by [@athal7](https://github.com/athal7) ([`0ee6ac0`](https://github.com/agent-of-empires/agent-of-empires/commit/0ee6ac09db53c2dbd00d72fb88c4f397acd2b5de))
- **acp:** End superseded terminal handoffs instead of retrying them in [#6713](https://github.com/agent-of-empires/agent-of-empires/pull/6713) by [@mrfelton](https://github.com/mrfelton) ([`a55410f`](https://github.com/agent-of-empires/agent-of-empires/commit/a55410ff0447be7a8bd6d774c0d300861cc882c1))
- **web:** Keep the iPhone app inside the window iOS draws in [#6907](https://github.com/agent-of-empires/agent-of-empires/pull/6907) by [@njbrake](https://github.com/njbrake) ([`4008040`](https://github.com/agent-of-empires/agent-of-empires/commit/4008040451a93d4be12e5039f18c654fc1583a2a))
- **web:** Tell iPhone users to re-add an app installed with a translucent status bar in [#6924](https://github.com/agent-of-empires/agent-of-empires/pull/6924) by [@njbrake](https://github.com/njbrake) ([`9330d60`](https://github.com/agent-of-empires/agent-of-empires/commit/9330d60dc35a1cf165361af7a18fa2b48bd6335e))
- **server:** Offer an ACP adapter install only for the path install writes in [#6809](https://github.com/agent-of-empires/agent-of-empires/pull/6809) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`90a6087`](https://github.com/agent-of-empires/agent-of-empires/commit/90a60873d04cd1f9b3e0df30690919f1a371b526))
- **cli:** Refuse remote passphrases shorter than 8 characters in [#6769](https://github.com/agent-of-empires/agent-of-empires/pull/6769) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`a725274`](https://github.com/agent-of-empires/agent-of-empires/commit/a7252745c9d83681238e818ca713da83d8d6ecf2))
- **agents:** Give every --help check one 15s timeout in [#6847](https://github.com/agent-of-empires/agent-of-empires/pull/6847) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`1e6da52`](https://github.com/agent-of-empires/agent-of-empires/commit/1e6da527ae6013efabba75a6c2dcc5737d1fb1cc))
- **web:** Preserve ACP prompts queued after clear in [#6658](https://github.com/agent-of-empires/agent-of-empires/pull/6658) by [@wufei-png](https://github.com/wufei-png) ([`b95df03`](https://github.com/agent-of-empires/agent-of-empires/commit/b95df0337b41270dc1e6525d4a8eb9e6199abca9))
- **projects:** Accept bundled agent as default tool in [#6926](https://github.com/agent-of-empires/agent-of-empires/pull/6926) by [@athal7](https://github.com/athal7) ([`d29058f`](https://github.com/agent-of-empires/agent-of-empires/commit/d29058f69b7ca45e766b3acba5be07810f6149c1))
- **web:** Send attachment-only prompt on desktop Enter in [#6759](https://github.com/agent-of-empires/agent-of-empires/pull/6759) by [@cwrau](https://github.com/cwrau) ([`0d557ec`](https://github.com/agent-of-empires/agent-of-empires/commit/0d557eca8542b41a2859ea9c3ebbc65157bb0f9e))
- **web:** Draw primary button labels in text-on-brand in [#6852](https://github.com/agent-of-empires/agent-of-empires/pull/6852) by [@klubrake](https://github.com/klubrake) ([`51a56a4`](https://github.com/agent-of-empires/agent-of-empires/commit/51a56a414cb5ab547604e70b269fee70940facab))
- **plugin:** Stop offering an older release as an update to a short version in [#6882](https://github.com/agent-of-empires/agent-of-empires/pull/6882) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`476ac40`](https://github.com/agent-of-empires/agent-of-empires/commit/476ac4097fc6c028be68d80685a799b5cd6cca29))
- **tui:** Store the Projects add form's fold as New Session does in [#6807](https://github.com/agent-of-empires/agent-of-empires/pull/6807) by [@klubrake](https://github.com/klubrake) ([`9351321`](https://github.com/agent-of-empires/agent-of-empires/commit/93513217e819e9d2627e72b43d1e0d173f7e7863))
- **web:** Keep MCP server row keys stable across duplicate names in [#6933](https://github.com/agent-of-empires/agent-of-empires/pull/6933) by [@ken3ypa](https://github.com/ken3ypa) ([`0f8149e`](https://github.com/agent-of-empires/agent-of-empires/commit/0f8149e012ba584e77725c27fb74896097cc690b))
- **server:** Show Starting for a Structured view Retry from Stopped in [#6085](https://github.com/agent-of-empires/agent-of-empires/pull/6085) by [@klubrake](https://github.com/klubrake) ([`e69645e`](https://github.com/agent-of-empires/agent-of-empires/commit/e69645ebb291ff678c3e39a1b74cb3878c147e6c))
- **hooks:** Keep a settings file intact when a hook event isn't an array in [#6928](https://github.com/agent-of-empires/agent-of-empires/pull/6928) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`2abb31e`](https://github.com/agent-of-empires/agent-of-empires/commit/2abb31ea88950d124aa2e2b72de32fa93e333deb))
- **web:** Show Compose as an icon below 390px so the label fits in [#6780](https://github.com/agent-of-empires/agent-of-empires/pull/6780) by [@klubrake](https://github.com/klubrake) ([`442f68d`](https://github.com/agent-of-empires/agent-of-empires/commit/442f68d218bb27bed0c6160143bcecca07416f96))
- **web:** Give a Profile an Edit configuration button for its trash settings in [#6937](https://github.com/agent-of-empires/agent-of-empires/pull/6937) by [@klubrake](https://github.com/klubrake) ([`cdfea2d`](https://github.com/agent-of-empires/agent-of-empires/commit/cdfea2d8dc31f1d5198dffbb9c6bdf5c5e63b696))
- Invalidate cached status on pane liveness changes in [#6685](https://github.com/agent-of-empires/agent-of-empires/pull/6685) by [@wufei-png](https://github.com/wufei-png) ([`7f60207`](https://github.com/agent-of-empires/agent-of-empires/commit/7f602075f574faac017758f5164152c9e53e3ada))
- **acp:** Make prompt retries idempotent in [#6814](https://github.com/agent-of-empires/agent-of-empires/pull/6814) by [@wufei-png](https://github.com/wufei-png) ([`961c133`](https://github.com/agent-of-empires/agent-of-empires/commit/961c13306ea1b7615e27f04359498718d87a7107))
- **web:** Keep the plugin sort note when a session opens in its own window in [#6941](https://github.com/agent-of-empires/agent-of-empires/pull/6941) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`a2c6a29`](https://github.com/agent-of-empires/agent-of-empires/commit/a2c6a297bafa658f2ae4f9f8ec6cb6a8f7f922fc))
- **acp:** Keep ended turn tokens out of cold replay in [#6756](https://github.com/agent-of-empires/agent-of-empires/pull/6756) by [@wufei-png](https://github.com/wufei-png) ([`510653b`](https://github.com/agent-of-empires/agent-of-empires/commit/510653b8bba803f0e968f1328275f11f2f178c89))
- **session:** Keep the workspace on a fork of a multi-repo session in [#6866](https://github.com/agent-of-empires/agent-of-empires/pull/6866) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`749e49b`](https://github.com/agent-of-empires/agent-of-empires/commit/749e49b27ab4eb74d73c6ab34dd2d29a450df89c))
- **acp:** Evict idle subagent routes and surface refusals in [#6950](https://github.com/agent-of-empires/agent-of-empires/pull/6950) by [@Seluj78](https://github.com/Seluj78) ([`4473f0d`](https://github.com/agent-of-empires/agent-of-empires/commit/4473f0d847e7f8bb45317200fa8f77a1078977cd))
- **web:** Keep a refused Compose draft until another tab writes later in [#6762](https://github.com/agent-of-empires/agent-of-empires/pull/6762) by [@klubrake](https://github.com/klubrake) ([`0a4a4e3`](https://github.com/agent-of-empires/agent-of-empires/commit/0a4a4e3d70e80b915ebf6c8efbb6e93d788c005f))
- **web:** Copy a Shift-drag selection in the live terminal in [#6771](https://github.com/agent-of-empires/agent-of-empires/pull/6771) by [@klubrake](https://github.com/klubrake) ([`0ea1a19`](https://github.com/agent-of-empires/agent-of-empires/commit/0ea1a1920b44a507c1d5f283739772dc47665cf0))
- **web:** Let Escape close a dialog as soon as its action fails in [#6948](https://github.com/agent-of-empires/agent-of-empires/pull/6948) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`a7e6ee9`](https://github.com/agent-of-empires/agent-of-empires/commit/a7e6ee99f91e3131c2b9e2aa3a264ba1d6a0b262))
- **web:** Keep focus on MCP toggle with same-named native server in [#6782](https://github.com/agent-of-empires/agent-of-empires/pull/6782) by [@ken3ypa](https://github.com/ken3ypa) ([`7c44596`](https://github.com/agent-of-empires/agent-of-empires/commit/7c4459623a63970702ec8a356c639dda2b18a596))
- **git:** Keep credential helpers set for one URL so worktree fetches work in [#6883](https://github.com/agent-of-empires/agent-of-empires/pull/6883) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`e8d91d4`](https://github.com/agent-of-empires/agent-of-empires/commit/e8d91d45144d81b9b56e563f47a779dfe3452649))
- **web:** Keep follow-ups in order while an attachment uploads in [#6929](https://github.com/agent-of-empires/agent-of-empires/pull/6929) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`5d97e0b`](https://github.com/agent-of-empires/agent-of-empires/commit/5d97e0bdcd7005c6b62bfb56c98ffe99a4b99f05))
- **cli:** Make aoe add respect a project's own sandbox setting in [#6966](https://github.com/agent-of-empires/agent-of-empires/pull/6966) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`85a0928`](https://github.com/agent-of-empires/agent-of-empires/commit/85a0928f0a47a2f1c0775d386b740c4edde533a8))
- **acp:** Require a hold for dangerous commands from Claude and Codex in [#6946](https://github.com/agent-of-empires/agent-of-empires/pull/6946) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`b6613cd`](https://github.com/agent-of-empires/agent-of-empires/commit/b6613cdcbf0259262a29b668a0b4aea758ff540a))
- **deps:** Bump ecdsa to 0.17.1 (RUSTSEC-2026-0675) in [#6984](https://github.com/agent-of-empires/agent-of-empires/pull/6984) by [@njbrake](https://github.com/njbrake) ([`062ed70`](https://github.com/agent-of-empires/agent-of-empires/commit/062ed7083217b52aa2e648bf432895e410c772e6))
- **web:** Join a broken terminal URL whose next row starts with a Unicode letter in [#6914](https://github.com/agent-of-empires/agent-of-empires/pull/6914) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`0a3d831`](https://github.com/agent-of-empires/agent-of-empires/commit/0a3d831a54bb116b0d76a255d35d80d38eed63e8))
- **tui:** Count plugin popup rows the way ratatui wraps them in [#6915](https://github.com/agent-of-empires/agent-of-empires/pull/6915) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`2cfae64`](https://github.com/agent-of-empires/agent-of-empires/commit/2cfae647bb1baf7eff7ac1fad355292710b69d95))
- **web:** Let Escape close the aoe tools dialog over closed phone sheets in [#6976](https://github.com/agent-of-empires/agent-of-empires/pull/6976) by [@klubrake](https://github.com/klubrake) ([`1a7a31e`](https://github.com/agent-of-empires/agent-of-empires/commit/1a7a31e84faf0389fd1b8b457cb7b60d5ec020c4))
- **web:** Make Login, Send and Snooze button labels readable on every builtin theme in [#6857](https://github.com/agent-of-empires/agent-of-empires/pull/6857) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`f1b810b`](https://github.com/agent-of-empires/agent-of-empires/commit/f1b810b737f917614bdc51fd9b6cf5a2e1283fe4))
- **agents:** Detect and launch cursor via cursor-agent fallback in [#6049](https://github.com/agent-of-empires/agent-of-empires/pull/6049) by [@Fangwenky](https://github.com/Fangwenky) ([`e90debf`](https://github.com/agent-of-empires/agent-of-empires/commit/e90debfed488419d550fe6cfdb166e3a5d784909))
- **web:** Focus the selected terminal on a sidebar click in [#6986](https://github.com/agent-of-empires/agent-of-empires/pull/6986) by [@njbrake](https://github.com/njbrake) ([`974c4ca`](https://github.com/agent-of-empires/agent-of-empires/commit/974c4cafd3d699c08eec0b255b125d046561d712))
- Make a session wait when its sandbox container is removed instead of silently getting a new one in [#6987](https://github.com/agent-of-empires/agent-of-empires/pull/6987) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`9f3c62b`](https://github.com/agent-of-empires/agent-of-empires/commit/9f3c62bcd08783c1cf3187ca41d81e42bf1ab739))
- **web:** Let Escape close dialogs once their action fails in [#7009](https://github.com/agent-of-empires/agent-of-empires/pull/7009) by [@njbrake](https://github.com/njbrake) ([`ff0fd95`](https://github.com/agent-of-empires/agent-of-empires/commit/ff0fd9580cf7c6b3406acd03b15c74b59d3e5f78))
- **serve:** Hold the lifetime lease before clearing serve state in [#6999](https://github.com/agent-of-empires/agent-of-empires/pull/6999) by [@athal7](https://github.com/athal7) ([`1044c4c`](https://github.com/agent-of-empires/agent-of-empires/commit/1044c4c1b0e10f3790cf1181a50b18694b780c07))
- **cli:** Guide Terminal stop on older Daemons in [#6904](https://github.com/agent-of-empires/agent-of-empires/pull/6904) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3226d3e`](https://github.com/agent-of-empires/agent-of-empires/commit/3226d3e115487e1d97c649879a6d9658d6ff8dd2))
- **web:** Accept typing after Enter in Settings text and number fields in [#7006](https://github.com/agent-of-empires/agent-of-empires/pull/7006) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`0681d58`](https://github.com/agent-of-empires/agent-of-empires/commit/0681d58228152c1245a0400de145afc95760bbb4))
- **session:** Preserve runtimes on indeterminate probes in [#5058](https://github.com/agent-of-empires/agent-of-empires/pull/5058) by [@jerome-benoit](https://github.com/jerome-benoit) ([`7283c0e`](https://github.com/agent-of-empires/agent-of-empires/commit/7283c0eb34469edf0cb6f8bc3d13c95495868263))
- **cli:** Inherit source session sandbox in aoe add --fork-from in [#6967](https://github.com/agent-of-empires/agent-of-empires/pull/6967) by [@remorser58](https://github.com/remorser58) ([`92ba073`](https://github.com/agent-of-empires/agent-of-empires/commit/92ba0738aa6fa8ac98fce485047479611cb550ca))
- **aoe-agent:** Make the per-turn step budget configurable in [#6936](https://github.com/agent-of-empires/agent-of-empires/pull/6936) by [@athal7](https://github.com/athal7) ([`974b9b9`](https://github.com/agent-of-empires/agent-of-empires/commit/974b9b99589b6e87665cba228b38df5e195628c1))
- **server:** Stop tokenless requests from locking out the login page in [#7031](https://github.com/agent-of-empires/agent-of-empires/pull/7031) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`5802fea`](https://github.com/agent-of-empires/agent-of-empires/commit/5802fea01eff291030ea809c0431597ad18172e7))
- **status:** Serve an idle plugin-hook agent as idle, not running in [#7032](https://github.com/agent-of-empires/agent-of-empires/pull/7032) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`4411b8f`](https://github.com/agent-of-empires/agent-of-empires/commit/4411b8ff27f319c9cdb150673f8c75d2a6a070b6))
- **web:** Keep the page in use when a Settings page appears late in [#7030](https://github.com/agent-of-empires/agent-of-empires/pull/7030) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`d9ea79b`](https://github.com/agent-of-empires/agent-of-empires/commit/d9ea79bf1040f36833deb86fb97cb0f22b4d7671))
- **mcp:** Follow the project sandbox setting when create_session omits it in [#7043](https://github.com/agent-of-empires/agent-of-empires/pull/7043) by [@Wh-tjsxi](https://github.com/Wh-tjsxi) ([`2a8d764`](https://github.com/agent-of-empires/agent-of-empires/commit/2a8d764ec4b9f27abb9f3030d02665dbf43bde55))
- **web:** Keep focus and start failures right when a state card leaves in [#7050](https://github.com/agent-of-empires/agent-of-empires/pull/7050) by [@klubrake](https://github.com/klubrake) ([`1bb4ed3`](https://github.com/agent-of-empires/agent-of-empires/commit/1bb4ed3c10fa603a0c227cd32b990e8bddf5f2c8))
- **acp:** Scope queue clears to selected prompt ids in [#6813](https://github.com/agent-of-empires/agent-of-empires/pull/6813) by [@wufei-png](https://github.com/wufei-png) ([`332627a`](https://github.com/agent-of-empires/agent-of-empires/commit/332627ae5022d9e06c1d7a43979f0ee37e24be71))
- **web:** Seed bracketed paste mode so multi-line pastes are not submitted per line in [#6399](https://github.com/agent-of-empires/agent-of-empires/pull/6399) by [@jordanebachelet](https://github.com/jordanebachelet) ([`07aea70`](https://github.com/agent-of-empires/agent-of-empires/commit/07aea70562e09f9c960c82706bdbc31598d935c8))
- **plugin-api:** Keep a message key and a kept message only once saved in [#7004](https://github.com/agent-of-empires/agent-of-empires/pull/7004) by [@cwrau](https://github.com/cwrau) ([`b256cb6`](https://github.com/agent-of-empires/agent-of-empires/commit/b256cb6d28351142d0e4470284afdfe2acb573bb))
- **aoe-agent:** Give the model the reason a tool call failed in [#7003](https://github.com/agent-of-empires/agent-of-empires/pull/7003) by [@athal7](https://github.com/athal7) ([`81831b4`](https://github.com/agent-of-empires/agent-of-empires/commit/81831b4c22473873d3b5be19930b094f26acaeac))
- **web:** Resume deferred ACP prompts after a Clear refusal during reconnect in [#7073](https://github.com/agent-of-empires/agent-of-empires/pull/7073) by [@lumpen-mya](https://github.com/lumpen-mya) ([`77c4bce`](https://github.com/agent-of-empires/agent-of-empires/commit/77c4bcec601926962a170d6b4803c27a7bda7031))
- **web:** Only ignore a repeat of the same Profile action while it is out in [#7084](https://github.com/agent-of-empires/agent-of-empires/pull/7084) by [@klubrake](https://github.com/klubrake) ([`cabc21c`](https://github.com/agent-of-empires/agent-of-empires/commit/cabc21ce9c288e7f1300e0b77232ac004192e1d5))
- **web:** Handle a click that lands before effects run in [#7068](https://github.com/agent-of-empires/agent-of-empires/pull/7068) by [@njbrake](https://github.com/njbrake) ([`ea456ad`](https://github.com/agent-of-empires/agent-of-empires/commit/ea456adf077471768aadf94b3c3966c3dfb6912e))
- **status:** Clear Running when a hookless tmux pane dies in [#7105](https://github.com/agent-of-empires/agent-of-empires/pull/7105) by [@cwrau](https://github.com/cwrau) ([`f9d4100`](https://github.com/agent-of-empires/agent-of-empires/commit/f9d410095e730438575c57f85d881cfb1e678de7))
- **plugin:** Install plugins while another account's disk image is attached in [#7049](https://github.com/agent-of-empires/agent-of-empires/pull/7049) by [@njbrake](https://github.com/njbrake) ([`47456f5`](https://github.com/agent-of-empires/agent-of-empires/commit/47456f538fcd0f3d75ee3a796b4e677defca2c6b))
- **status:** Drop the previous process's status when a session restarts in [#7081](https://github.com/agent-of-empires/agent-of-empires/pull/7081) by [@njbrake](https://github.com/njbrake) ([`fdcd3b5`](https://github.com/agent-of-empires/agent-of-empires/commit/fdcd3b5f44456e4224893d2fa4c0c1eb5fb353be))
- **build:** Use the bundled lld for arm64 Linux debug builds in [#7091](https://github.com/agent-of-empires/agent-of-empires/pull/7091) by [@njbrake](https://github.com/njbrake) ([`6c38a41`](https://github.com/agent-of-empires/agent-of-empires/commit/6c38a411e490f3a8f49d7f80388f5a1d92935583))
- **web:** Keep focus on a plugin page's Back across the phone breakpoint in [#7080](https://github.com/agent-of-empires/agent-of-empires/pull/7080) by [@njbrake](https://github.com/njbrake) ([`1ce1f20`](https://github.com/agent-of-empires/agent-of-empires/commit/1ce1f20fd9bfc06fdc6fe37c0e7535839a01c125))
- **serve:** Return the file-watch dispatcher on daemon shutdown in [#7040](https://github.com/agent-of-empires/agent-of-empires/pull/7040) by [@njbrake](https://github.com/njbrake) ([`2ff6047`](https://github.com/agent-of-empires/agent-of-empires/commit/2ff604766c1b2fdd574c9e7fd9d8101d1ed0c8bb))
- **web:** Show Ctrl on the phone key row while the keyboard is open in [#7019](https://github.com/agent-of-empires/agent-of-empires/pull/7019) by [@njbrake](https://github.com/njbrake) ([`678e542`](https://github.com/agent-of-empires/agent-of-empires/commit/678e542398d4c2ddcf97fb3cdaabcbd1cb9d43fd))
- **suggestions:** Hold auto-start project slot until its turn begins in [#7000](https://github.com/agent-of-empires/agent-of-empires/pull/7000) by [@athal7](https://github.com/athal7) ([`e3594a2`](https://github.com/agent-of-empires/agent-of-empires/commit/e3594a29eaa95edf930776ff091d7b155e388ccf))
- **web:** Keep header controls clear of a long plugin page title in [#7110](https://github.com/agent-of-empires/agent-of-empires/pull/7110) by [@njbrake](https://github.com/njbrake) ([`0add127`](https://github.com/agent-of-empires/agent-of-empires/commit/0add1277c2f9ad9154ea8248027816e0e683f369))
- **ci:** Recover guard re-runs that GitHub never starts in [#7086](https://github.com/agent-of-empires/agent-of-empires/pull/7086) by [@njbrake](https://github.com/njbrake) ([`b628185`](https://github.com/agent-of-empires/agent-of-empires/commit/b628185e3ecfa71d4be21cc9fa8c65369c503b66))
- **daemon:** Name the worker_not_ready refusal in its error code header in [#7111](https://github.com/agent-of-empires/agent-of-empires/pull/7111) by [@njbrake](https://github.com/njbrake) ([`8805e0a`](https://github.com/agent-of-empires/agent-of-empires/commit/8805e0af7c1b67aeae9dc34b2990cb0438097c1b))
- **acp:** Preserve live conversations after request errors in [#5059](https://github.com/agent-of-empires/agent-of-empires/pull/5059) by [@jerome-benoit](https://github.com/jerome-benoit) ([`97ff374`](https://github.com/agent-of-empires/agent-of-empires/commit/97ff374823cc202cddc010a0c6d30b03576e27aa))
- **web:** Keep a newer Profile list and Create form when an older request finishes later in [#7093](https://github.com/agent-of-empires/agent-of-empires/pull/7093) by [@klubrake](https://github.com/klubrake) ([`14a59fb`](https://github.com/agent-of-empires/agent-of-empires/commit/14a59fb29a4d7cf24f25353b2fad2be666014d86))
- **plugin:** Say why a dev plugin's agent is unavailable on a remote daemon in [#6962](https://github.com/agent-of-empires/agent-of-empires/pull/6962) by [@njbrake](https://github.com/njbrake) ([`e6c09e8`](https://github.com/agent-of-empires/agent-of-empires/commit/e6c09e86c072a41e28d3bc4383b173f0ddf55ce5))
- **plugins:** Make the extension offer wait for a deliberate answer in [#7115](https://github.com/agent-of-empires/agent-of-empires/pull/7115) by [@njbrake](https://github.com/njbrake) ([`b8185eb`](https://github.com/agent-of-empires/agent-of-empires/commit/b8185ebe8a96ce1219b80827d5cb3823460d3d9a))
- **agents:** Detect Cursor by its own binary, not any 'agent' on PATH in [#6956](https://github.com/agent-of-empires/agent-of-empires/pull/6956) by [@njbrake](https://github.com/njbrake) ([`8cbd12b`](https://github.com/agent-of-empires/agent-of-empires/commit/8cbd12bca3870b347e3070d42b08ba706bcf2f52))


### Features

- **tui:** Draw New Session's pickers inside its own frame in [#6747](https://github.com/agent-of-empires/agent-of-empires/pull/6747) by [@klubrake](https://github.com/klubrake) ([`4d535fb`](https://github.com/agent-of-empires/agent-of-empires/commit/4d535fb559cad76d71d2e0b959fec5f6fd4405a4))
- **web:** Fold the project dialog's session defaults under More options in [#6754](https://github.com/agent-of-empires/agent-of-empires/pull/6754) by [@klubrake](https://github.com/klubrake) ([`11e4efa`](https://github.com/agent-of-empires/agent-of-empires/commit/11e4efa462b18a664b70858756a28ad818244da6))
- **projects:** Set a project's default agent from the CLI in [#6694](https://github.com/agent-of-empires/agent-of-empires/pull/6694) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`4b63742`](https://github.com/agent-of-empires/agent-of-empires/commit/4b63742aa0bac0c5c937c7cbee9bc61e30cc530a))
- **web:** Regroup Settings into 8 groups with new page routes, redirecting the old ones in [#6789](https://github.com/agent-of-empires/agent-of-empires/pull/6789) by [@klubrake](https://github.com/klubrake) ([`bddd7a1`](https://github.com/agent-of-empires/agent-of-empires/commit/bddd7a1efac74fb42cf7ca29094550d6c83d40cf))
- **web:** Remember the picked plugin sort after a reload in [#6930](https://github.com/agent-of-empires/agent-of-empires/pull/6930) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`95401ed`](https://github.com/agent-of-empires/agent-of-empires/commit/95401ed5256d3887a00d38dc39278ba84b9d2830))
- **tui:** Sandbox image pull line with progress, hide, cancel and lasting outcomes in [#5942](https://github.com/agent-of-empires/agent-of-empires/pull/5942) by [@klubrake](https://github.com/klubrake) ([`afa048c`](https://github.com/agent-of-empires/agent-of-empires/commit/afa048c47ae370a534c4c03b15b0fbd09b1fa4c1))
- **web:** Answer agent requests from a bar over the phone composer in [#6867](https://github.com/agent-of-empires/agent-of-empires/pull/6867) by [@klubrake](https://github.com/klubrake) ([`30ca43d`](https://github.com/agent-of-empires/agent-of-empires/commit/30ca43ddcd520e6dcc8b0c6a328b2dc0b37f331c))
- **cli:** Create one host session in a default-sandbox profile with aoe add --no-sandbox in [#6958](https://github.com/agent-of-empires/agent-of-empires/pull/6958) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`3effd95`](https://github.com/agent-of-empires/agent-of-empires/commit/3effd95beea006bebb0843937eb18e226f46610d))
- **sessions:** Tell a plugin what a suggestion-started session is for in [#6750](https://github.com/agent-of-empires/agent-of-empires/pull/6750) by [@athal7](https://github.com/athal7) ([`e1937a1`](https://github.com/agent-of-empires/agent-of-empires/commit/e1937a18fd8cd80c14f71c0aa1e9bdade210f7eb))
- **plugin-api:** De-duplicate sessions.message.send with an idempotency key in [#6922](https://github.com/agent-of-empires/agent-of-empires/pull/6922) by [@cwrau](https://github.com/cwrau) ([`220059a`](https://github.com/agent-of-empires/agent-of-empires/commit/220059aec836fbbaf9907c5bb84667cf0ad4533b))
- **projects:** Set a project's default agent in [#6682](https://github.com/agent-of-empires/agent-of-empires/pull/6682) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`890257b`](https://github.com/agent-of-empires/agent-of-empires/commit/890257b74b252917ce6915c272f41ad998c5a93a))
- **web:** Draw Settings › Worktrees with a live path preview in [#6944](https://github.com/agent-of-empires/agent-of-empires/pull/6944) by [@klubrake](https://github.com/klubrake) ([`cc42bb0`](https://github.com/agent-of-empires/agent-of-empires/commit/cc42bb0501d08ca54e6b4bcaadbb54bd7cb30445))
- **sessions:** Serve a surface document per Session in [#6799](https://github.com/agent-of-empires/agent-of-empires/pull/6799) by [@athal7](https://github.com/athal7) ([`8dcf44b`](https://github.com/agent-of-empires/agent-of-empires/commit/8dcf44bac88cda8eb1490e2fd6d907b21b65bf32))
- Add a Last activity sort to the shared sidebar view in [#6723](https://github.com/agent-of-empires/agent-of-empires/pull/6723) by [@cwrau](https://github.com/cwrau) ([`c25ab1b`](https://github.com/agent-of-empires/agent-of-empires/commit/c25ab1b3b0f23eba5b06a4dded7e15b264f78920))
- **web:** Say under the composer what Send will do in [#6879](https://github.com/agent-of-empires/agent-of-empires/pull/6879) by [@klubrake](https://github.com/klubrake) ([`9c78ec4`](https://github.com/agent-of-empires/agent-of-empires/commit/9c78ec4c4ebd147042254ada5f68d3b0855763c8))
- **plugin-api:** Let a manifest declare pane detection rules in [#6818](https://github.com/agent-of-empires/agent-of-empires/pull/6818) by [@athal7](https://github.com/athal7) ([`416978d`](https://github.com/agent-of-empires/agent-of-empires/commit/416978dc4dcb6b79b650482aa9ac9d9911c8f5dd))
- **cli:** Let scripts tell a generated session title apart in session show --json in [#6968](https://github.com/agent-of-empires/agent-of-empires/pull/6968) by [@tobiaspal](https://github.com/tobiaspal) ([`2d7baa0`](https://github.com/agent-of-empires/agent-of-empires/commit/2d7baa04a64addb5e1cf09b98b0c0a81d10ae1c9))
- **web:** Show the Profile row without opening More options in [#6969](https://github.com/agent-of-empires/agent-of-empires/pull/6969) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`aaa0d5b`](https://github.com/agent-of-empires/agent-of-empires/commit/aaa0d5b412c48ac218cb2254cfd4c787f423bfe8))
- **tui:** Show the Profile row without opening More options in [#6973](https://github.com/agent-of-empires/agent-of-empires/pull/6973) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`c9d707f`](https://github.com/agent-of-empires/agent-of-empires/commit/c9d707f2875e6edd244fbbbe64b48becf3368145))
- **plugin-api:** Declare templated launch env for agent integrations in [#6615](https://github.com/agent-of-empires/agent-of-empires/pull/6615) by [@athal7](https://github.com/athal7) ([`c1e6ca7`](https://github.com/agent-of-empires/agent-of-empires/commit/c1e6ca74e6f9064e3f895827d7f397c036049038))
- **plugins:** Feature plugin-grok 0.1.0 in [#6982](https://github.com/agent-of-empires/agent-of-empires/pull/6982) by [@njbrake](https://github.com/njbrake) ([`70c442d`](https://github.com/agent-of-empires/agent-of-empires/commit/70c442dbf756e6f99bfb3a10d0834a916a8b85db))
- **acp:** Attribute event-store reads by caller in [#6884](https://github.com/agent-of-empires/agent-of-empires/pull/6884) by [@mrfelton](https://github.com/mrfelton) ([`169c0b8`](https://github.com/agent-of-empires/agent-of-empires/commit/169c0b82768fd80c32bc74c78a04cbcb4f225c12))
- **web:** Drop Ctrl from the phone terminal's default key row in [#6988](https://github.com/agent-of-empires/agent-of-empires/pull/6988) by [@klubrake](https://github.com/klubrake) ([`2f9d389`](https://github.com/agent-of-empires/agent-of-empires/commit/2f9d389ebe4f721c37947bf50b37bd89e4f4fb08))
- **web:** Show Keep Sessions running only for a Linux daemon in [#6989](https://github.com/agent-of-empires/agent-of-empires/pull/6989) by [@klubrake](https://github.com/klubrake) ([`6e31c26`](https://github.com/agent-of-empires/agent-of-empires/commit/6e31c266ec35bed3bfb8fff7f624613306be3cdb))
- **plugin-api:** Let a plugin place a page in the desktop sidebar in [#6980](https://github.com/agent-of-empires/agent-of-empires/pull/6980) by [@njbrake](https://github.com/njbrake) ([`b879ea4`](https://github.com/agent-of-empires/agent-of-empires/commit/b879ea49bc908aee5e6f644bfbd081ea7d2c70f6))
- **mcp:** Let sessions ask their user for access, links, adoption and searches in [#6767](https://github.com/agent-of-empires/agent-of-empires/pull/6767) by [@cwrau](https://github.com/cwrau) ([`e4362af`](https://github.com/agent-of-empires/agent-of-empires/commit/e4362afaddffbaeb1f2d4b7681de231958ab7c25))
- **web:** Type a dropped image's path into the terminal in [#7010](https://github.com/agent-of-empires/agent-of-empires/pull/7010) by [@njbrake](https://github.com/njbrake) ([`09cad98`](https://github.com/agent-of-empires/agent-of-empires/commit/09cad983bbc4d5f39ad65686252a22576da4d71d))
- **plugin-api:** Let a plugin ACP adapter declare launch arguments in [#6961](https://github.com/agent-of-empires/agent-of-empires/pull/6961) by [@njbrake](https://github.com/njbrake) ([`521a9e6`](https://github.com/agent-of-empires/agent-of-empires/commit/521a9e6ddf9bd3526723c15cc6681128d3d01854))
- **plugin-api:** Let a plugin page opt in to split view in [#6983](https://github.com/agent-of-empires/agent-of-empires/pull/6983) by [@njbrake](https://github.com/njbrake) ([`6ad6050`](https://github.com/agent-of-empires/agent-of-empires/commit/6ad6050fea7a49a5211a0fa251f4150f8c62703b))
- **tui:** Show the Profile tag before the title so it stays on narrow rows in [#7007](https://github.com/agent-of-empires/agent-of-empires/pull/7007) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`ca89384`](https://github.com/agent-of-empires/agent-of-empires/commit/ca8938467552966217cd6af2e1f896edad464a37))
- **web:** Head a sidebar plugin page like a session in [#7020](https://github.com/agent-of-empires/agent-of-empires/pull/7020) by [@njbrake](https://github.com/njbrake) ([`efe6d37`](https://github.com/agent-of-empires/agent-of-empires/commit/efe6d372fd5d5f9046869b7cdacde36a4708be6c))
- **web:** Show stopped, container-gone and adapter states as transcript cards in [#7028](https://github.com/agent-of-empires/agent-of-empires/pull/7028) by [@klubrake](https://github.com/klubrake) ([`5d20528`](https://github.com/agent-of-empires/agent-of-empires/commit/5d20528de1014b47b7cdff85ef0a7c679f9c3a56))
- **tui:** List custom agents declared only in a profile in [#6977](https://github.com/agent-of-empires/agent-of-empires/pull/6977) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`7599ac1`](https://github.com/agent-of-empires/agent-of-empires/commit/7599ac1009cd74369c5c3d15b4ecd3f1c1722ae0))
- **web:** List Profiles in Settings with the picked one beside it in [#6963](https://github.com/agent-of-empires/agent-of-empires/pull/6963) by [@klubrake](https://github.com/klubrake) ([`e327539`](https://github.com/agent-of-empires/agent-of-empires/commit/e32753975bec4f07b7ad342675b051047c0d4487))
- **daemon:** Honor if_highest_seq and optional initiator on POST /api/sessions/{id}/stop in [#6798](https://github.com/agent-of-empires/agent-of-empires/pull/6798) by [@mrfelton](https://github.com/mrfelton) ([`6cdb425`](https://github.com/agent-of-empires/agent-of-empires/commit/6cdb4256e7655e853aa3d9b0a1e4ee6eeb95ef8a))
- Show a one-time Home notice when a migration rewrites a setting in [#7029](https://github.com/agent-of-empires/agent-of-empires/pull/7029) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`192ffe9`](https://github.com/agent-of-empires/agent-of-empires/commit/192ffe946af1142aa4505ba4906921f6d2838e4a))
- **web:** Render tool inputs and outputs by what they hold in [#7048](https://github.com/agent-of-empires/agent-of-empires/pull/7048) by [@cwrau](https://github.com/cwrau) ([`ab06426`](https://github.com/agent-of-empires/agent-of-empires/commit/ab06426949661796e9cdaafdf4dab0373cb88579))
- **tui:** Filter the session list by status, agent and project in [#7015](https://github.com/agent-of-empires/agent-of-empires/pull/7015) by [@athal7](https://github.com/athal7) ([`80e340a`](https://github.com/agent-of-empires/agent-of-empires/commit/80e340a1995c9787119562815c3df368c71f33ad))
- **web:** Give every tool input and output field its own card in [#7078](https://github.com/agent-of-empires/agent-of-empires/pull/7078) by [@cwrau](https://github.com/cwrau) ([`bb72c96`](https://github.com/agent-of-empires/agent-of-empires/commit/bb72c96c4f3a1aab44b75a84adb9e4a29e421626))
- **web:** Make phone header links tappable, fold plugin items into +N in [#7070](https://github.com/agent-of-empires/agent-of-empires/pull/7070) by [@cwrau](https://github.com/cwrau) ([`d7b5fb4`](https://github.com/agent-of-empires/agent-of-empires/commit/d7b5fb4f6d46b2d7cfaf534132ee05b9ab1fd25d))
- **web:** Draw Idle & sleep from the real idle and sleep rows in [#7094](https://github.com/agent-of-empires/agent-of-empires/pull/7094) by [@klubrake](https://github.com/klubrake) ([`bc09b58`](https://github.com/agent-of-empires/agent-of-empires/commit/bc09b584bca6b3878e4a37934917eb377e149300))
- **plugins:** Forward page swipes, shortcuts, and focus in [#7041](https://github.com/agent-of-empires/agent-of-empires/pull/7041) by [@njbrake](https://github.com/njbrake) ([`975bde4`](https://github.com/agent-of-empires/agent-of-empires/commit/975bde4ae4f60008967972452b65687d43ec2b93))
- **web:** Wait for response before approval and question pushes in [#7002](https://github.com/agent-of-empires/agent-of-empires/pull/7002) by [@athal7](https://github.com/athal7) ([`3202cb8`](https://github.com/agent-of-empires/agent-of-empires/commit/3202cb85c5d84605f981e87d10b96a8ae5baf6f7))
- **web:** Pick the theme from a swatch grid shared by every Profile in [#7095](https://github.com/agent-of-empires/agent-of-empires/pull/7095) by [@klubrake](https://github.com/klubrake) ([`e526af8`](https://github.com/agent-of-empires/agent-of-empires/commit/e526af810173393da357325cb6f95f2f6c26a8ca))
- **plugin-api:** Let a plugin page open external links in [#6489](https://github.com/agent-of-empires/agent-of-empires/pull/6489) by [@iamdevnull](https://github.com/iamdevnull) ([`e85004f`](https://github.com/agent-of-empires/agent-of-empires/commit/e85004f0d88a2aecb780d4f1278e9d0372753e49))
- **web:** Add a hands-free voice mode to structured sessions in [#6874](https://github.com/agent-of-empires/agent-of-empires/pull/6874) by [@athal7](https://github.com/athal7) ([`24b0965`](https://github.com/agent-of-empires/agent-of-empires/commit/24b096511bf607da775bde6edd82227c4dd8ca8a))
- **plugins:** Opt-in companion extension install in [#6998](https://github.com/agent-of-empires/agent-of-empires/pull/6998) by [@athal7](https://github.com/athal7) ([`fd5795c`](https://github.com/agent-of-empires/agent-of-empires/commit/fd5795c600c877d8aa1ea57c86ab7c8636f722cf))


### Performance

- **acp:** Open the structured view from checkpoints, not a full replay in [#6810](https://github.com/agent-of-empires/agent-of-empires/pull/6810) by [@Seluj78](https://github.com/Seluj78) ([`0103e6a`](https://github.com/agent-of-empires/agent-of-empires/commit/0103e6a35e9b3d5f066f1fffa0f0bdef059f153a))
- **acp:** Bound the in-flight background-agent probe by created_at in [#6790](https://github.com/agent-of-empires/agent-of-empires/pull/6790) by [@mrfelton](https://github.com/mrfelton) ([`9fd60a1`](https://github.com/agent-of-empires/agent-of-empires/commit/9fd60a1bf276e800652864b1b33e4d9a7610f119))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.28.0...v1.29.0

## [1.28.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.28.0) - 2026-12-11


### Bug Fixes

- **release:** Let release-plz handle aoe-daemon-client, new since v1.26.0 in [#6187](https://github.com/agent-of-empires/agent-of-empires/pull/6187) by [@njbrake](https://github.com/njbrake) ([`355d27b`](https://github.com/agent-of-empires/agent-of-empires/commit/355d27b467f32bd09a7f4ebaf5cc62aa1e67930b))
- **mcp:** Keep the sending session on prompts between sessions in [#6188](https://github.com/agent-of-empires/agent-of-empires/pull/6188) by [@Seluj78](https://github.com/Seluj78) ([`f80442e`](https://github.com/agent-of-empires/agent-of-empires/commit/f80442eab881e1a9f323db951c54ea02a81121b8))
- **plugin:** Bound host requests queued to a stalled worker and skip abandoned ones in [#6189](https://github.com/agent-of-empires/agent-of-empires/pull/6189) by [@Seluj78](https://github.com/Seluj78) ([`3627c2a`](https://github.com/agent-of-empires/agent-of-empires/commit/3627c2ae9aab229515a94ab66a949e76f7cdcdd9))
- **tui:** Offer the link's prompt when a first prompt is not delivered in [#6303](https://github.com/agent-of-empires/agent-of-empires/pull/6303) by [@athal7](https://github.com/athal7) ([`4c03f57`](https://github.com/agent-of-empires/agent-of-empires/commit/4c03f5708293938a22fcb183dbdb5d28ddfcb112))
- **acp:** Check a stored resume and start the sandbox before a Terminal switch (#5713, #5673) in [#6307](https://github.com/agent-of-empires/agent-of-empires/pull/6307) by [@Seluj78](https://github.com/Seluj78) ([`0a3c587`](https://github.com/agent-of-empires/agent-of-empires/commit/0a3c587b14c558ecbfae52cdc7fd5e6c540dec2f))
- **plugin:** Only advertise featured-installable updates in [#6268](https://github.com/agent-of-empires/agent-of-empires/pull/6268) by [@athal7](https://github.com/athal7) ([`74b7066`](https://github.com/agent-of-empires/agent-of-empires/commit/74b7066d5f6633a70b111511eadfdce47bec4cbf))
- **cli:** Route group moves through daemon in [#6609](https://github.com/agent-of-empires/agent-of-empires/pull/6609) by [@jerome-benoit](https://github.com/jerome-benoit) ([`21bfffc`](https://github.com/agent-of-empires/agent-of-empires/commit/21bfffcfc933065c69111cd09b459045930a1dc6))
- **cli:** Route worktree name edits through daemon in [#6604](https://github.com/agent-of-empires/agent-of-empires/pull/6604) by [@jerome-benoit](https://github.com/jerome-benoit) ([`d5d4f83`](https://github.com/agent-of-empires/agent-of-empires/commit/d5d4f837af502d3d8237ba04dabb1a97b4a32364))
- **ci:** Use the kache remote only on events its roles trust in [#6597](https://github.com/agent-of-empires/agent-of-empires/pull/6597) by [@njbrake](https://github.com/njbrake) ([`d478c77`](https://github.com/agent-of-empires/agent-of-empires/commit/d478c773bcac0ae7bf9c662598b884bbe1c0d4d7))
- **web:** Wrap the list options tooltip inside a phone, and read its open colour once settled in [#6576](https://github.com/agent-of-empires/agent-of-empires/pull/6576) by [@klubrake](https://github.com/klubrake) ([`81c5d08`](https://github.com/agent-of-empires/agent-of-empires/commit/81c5d08979566410cc0f87cd4644da2457ec93a7))
- **web:** Open a row's actions when its ⋯ is right-clicked in [#6573](https://github.com/agent-of-empires/agent-of-empires/pull/6573) by [@klubrake](https://github.com/klubrake) ([`7a73261`](https://github.com/agent-of-empires/agent-of-empires/commit/7a7326110b80ea14f357cb7c0ab92d8567d6ae96))
- **web:** Mount the phone key bar before the live socket opens in [#6557](https://github.com/agent-of-empires/agent-of-empires/pull/6557) by [@klubrake](https://github.com/klubrake) ([`2b062fe`](https://github.com/agent-of-empires/agent-of-empires/commit/2b062fe00c3473bc8515f3ce6f49fe4393b1b7d1))
- **tui:** Reach a confirm dialog's checkbox with the arrows and say how in [#6457](https://github.com/agent-of-empires/agent-of-empires/pull/6457) by [@njbrake](https://github.com/njbrake) ([`386edd5`](https://github.com/agent-of-empires/agent-of-empires/commit/386edd5535008418ad2ff02e06d200c9dd665ca2))
- **status:** Keep Claude sessions running when focus mode hides messages in [#6585](https://github.com/agent-of-empires/agent-of-empires/pull/6585) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`1920e67`](https://github.com/agent-of-empires/agent-of-empires/commit/1920e67ae7ae4815d5f775ebdedf576add57b478))
- **web:** Name the Projects row's shortcut instead of announcing a menu in [#6577](https://github.com/agent-of-empires/agent-of-empires/pull/6577) by [@klubrake](https://github.com/klubrake) ([`a494b59`](https://github.com/agent-of-empires/agent-of-empires/commit/a494b59a329ae63023ddc2cc41c81bfbe485dd6a))
- **process:** Stop setsid descendants when a runner settles in [#6221](https://github.com/agent-of-empires/agent-of-empires/pull/6221) by [@Seluj78](https://github.com/Seluj78) ([`d8a1c78`](https://github.com/agent-of-empires/agent-of-empires/commit/d8a1c78cc75c4c0768c8690624c0fe7fbda27a23))
- **web:** Keep a refused Compose draft and stop stray key holds in [#6639](https://github.com/agent-of-empires/agent-of-empires/pull/6639) by [@klubrake](https://github.com/klubrake) ([`e605a35`](https://github.com/agent-of-empires/agent-of-empires/commit/e605a359d6f6071d43737224dcf981636f1c3e6b))
- **web:** Remove focus highlight from agent pane and composer in [#6586](https://github.com/agent-of-empires/agent-of-empires/pull/6586) by [@cwrau](https://github.com/cwrau) ([`0602f42`](https://github.com/agent-of-empires/agent-of-empires/commit/0602f422b268bf1ed4e4cb01d58d751c1a94a937))
- **acp:** Let a custom agent inherit its base adapter's MCP credential-reference support in [#6660](https://github.com/agent-of-empires/agent-of-empires/pull/6660) by [@cwrau](https://github.com/cwrau) ([`e23fdff`](https://github.com/agent-of-empires/agent-of-empires/commit/e23fdffa7a03018a7f933ff99e72ae2e37d8c8c2))
- **web:** Group consecutive tool calls and thinking together in [#6587](https://github.com/agent-of-empires/agent-of-empires/pull/6587) by [@cwrau](https://github.com/cwrau) ([`69dfb24`](https://github.com/agent-of-empires/agent-of-empires/commit/69dfb24a0d2c01f2336dc5c9f1850edeb953b861))
- **acp:** Bound WS replay and report a cursor outside retained history in [#6206](https://github.com/agent-of-empires/agent-of-empires/pull/6206) by [@Seluj78](https://github.com/Seluj78) ([`7f8c6d1`](https://github.com/agent-of-empires/agent-of-empires/commit/7f8c6d101dbd9b47a9d7f00b6ac533bc946cc622))
- **web:** Clear a stale Compose refusal and end holds on deselect in [#6670](https://github.com/agent-of-empires/agent-of-empires/pull/6670) by [@klubrake](https://github.com/klubrake) ([`246c590`](https://github.com/agent-of-empires/agent-of-empires/commit/246c590b617145e3bb2eb28d4de42a965411307b))
- **web:** End a scrollbar drag and drop queued notches when the terminal goes inactive in [#6709](https://github.com/agent-of-empires/agent-of-empires/pull/6709) by [@klubrake](https://github.com/klubrake) ([`b271c13`](https://github.com/agent-of-empires/agent-of-empires/commit/b271c131674d14142ba5df6c8e6664c7cb1d0908))
- **acp:** Clear the agent entry name when an account swap changes the tool in [#6674](https://github.com/agent-of-empires/agent-of-empires/pull/6674) by [@cwrau](https://github.com/cwrau) ([`9f0f220`](https://github.com/agent-of-empires/agent-of-empires/commit/9f0f2201fa7415d5f49d8569e2046261d531cd84))
- **acp:** Run the aoe-agent Bash tool through a shell in [#6647](https://github.com/agent-of-empires/agent-of-empires/pull/6647) by [@athal7](https://github.com/athal7) ([`9d69dbc`](https://github.com/agent-of-empires/agent-of-empires/commit/9d69dbc73dc1f8821dc2f4d9a137a9cd9706b6c1))
- **acp:** Carry prompts accepted before assignment across restart in [#6195](https://github.com/agent-of-empires/agent-of-empires/pull/6195) by [@Seluj78](https://github.com/Seluj78) ([`bb8ed75`](https://github.com/agent-of-empires/agent-of-empires/commit/bb8ed75b38811e26a52a5eca836640dd6e0848e9))
- **web:** Retry the unreachable banner in place and track Offline live in [#6726](https://github.com/agent-of-empires/agent-of-empires/pull/6726) by [@klubrake](https://github.com/klubrake) ([`a6b32ff`](https://github.com/agent-of-empires/agent-of-empires/commit/a6b32ffbd7dad4bcdae5f50aaebdd8cb200985aa))
- **web:** Keep another tab's newer Compose draft on a stale Send or Discard in [#6748](https://github.com/agent-of-empires/agent-of-empires/pull/6748) by [@klubrake](https://github.com/klubrake) ([`0f1f337`](https://github.com/agent-of-empires/agent-of-empires/commit/0f1f337b0156c8f097de8bd1d3ade9c0e2407698))
- **mcp:** Refuse a rejected token when no refresh token exists and report an unreadable login store in [#6712](https://github.com/agent-of-empires/agent-of-empires/pull/6712) by [@cwrau](https://github.com/cwrau) ([`fd70445`](https://github.com/agent-of-empires/agent-of-empires/commit/fd70445e70693072e6c974572896e98a75227a6f))
- **tmux:** Treat the cursor on a suggestion's first letter as an empty input box in [#6761](https://github.com/agent-of-empires/agent-of-empires/pull/6761) by [@cwrau](https://github.com/cwrau) ([`f75832f`](https://github.com/agent-of-empires/agent-of-empires/commit/f75832fa12794eb7723b09b642a07703c34d6cf9))
- **acp:** Checkpoint control folds so boot stops replaying every session log in [#6714](https://github.com/agent-of-empires/agent-of-empires/pull/6714) by [@Seluj78](https://github.com/Seluj78) ([`b628d2d`](https://github.com/agent-of-empires/agent-of-empires/commit/b628d2d338fbb1dfbf72b8997ca1e2524e2ba133))
- **server:** Reset the pen after seeding a live terminal grid in [#6783](https://github.com/agent-of-empires/agent-of-empires/pull/6783) by [@njbrake](https://github.com/njbrake) ([`e3a8b6e`](https://github.com/agent-of-empires/agent-of-empires/commit/e3a8b6e7deb8d56dacc5e387603ce785307edf5f))
- **web:** Keep iOS keyboard controls working on the phone terminal in [#6784](https://github.com/agent-of-empires/agent-of-empires/pull/6784) by [@njbrake](https://github.com/njbrake) ([`1fe5b98`](https://github.com/agent-of-empires/agent-of-empires/commit/1fe5b98dfe888cd1fff35390480e82b3e5c1baf7))
- **status:** Read Claude's unnumbered Yes/No permission prompt as Waiting in [#6795](https://github.com/agent-of-empires/agent-of-empires/pull/6795) by [@njbrake](https://github.com/njbrake) ([`850864f`](https://github.com/agent-of-empires/agent-of-empires/commit/850864fd83e387913dbf399ba23e22deb3751cac))
- **web:** Use the platform's font smoothing in every browser in [#6800](https://github.com/agent-of-empires/agent-of-empires/pull/6800) by [@njbrake](https://github.com/njbrake) ([`21288ec`](https://github.com/agent-of-empires/agent-of-empires/commit/21288ecd1c6ec77b35e6b023294c5b61fc355642))
- **omp:** Capture a positional startup prompt and stop replaying it in [#6229](https://github.com/agent-of-empires/agent-of-empires/pull/6229) by [@athal7](https://github.com/athal7) ([`e31fa11`](https://github.com/agent-of-empires/agent-of-empires/commit/e31fa118b856ce146df36c0df8b58fdf091555ac))
- **sandbox:** Accept Docker Desktop's /host_mnt workspace mount source in [#6817](https://github.com/agent-of-empires/agent-of-empires/pull/6817) by [@njbrake](https://github.com/njbrake) ([`ddf7a77`](https://github.com/agent-of-empires/agent-of-empires/commit/ddf7a77794bd0b2ee5b3316117790b5aba614cd0))
- **web:** Keep the installed iOS app inside its window with no keyboard in [#6815](https://github.com/agent-of-empires/agent-of-empires/pull/6815) by [@klubrake](https://github.com/klubrake) ([`644fd9e`](https://github.com/agent-of-empires/agent-of-empires/commit/644fd9e18f2dab3ee97949eaf5d3098f6393d2e2))
- **web:** Drop OSC sequences in stripAnsi so links read as drawn in [#6781](https://github.com/agent-of-empires/agent-of-empires/pull/6781) by [@klubrake](https://github.com/klubrake) ([`6d533e5`](https://github.com/agent-of-empires/agent-of-empires/commit/6d533e57e2260e2d3a60b434ceb6b25fb663c0a5))
- **tui:** Let plugin manager popups scroll to their last row in [#6768](https://github.com/agent-of-empires/agent-of-empires/pull/6768) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`3d087db`](https://github.com/agent-of-empires/agent-of-empires/commit/3d087db166c0ffc09f56f6aec756899788587fec))
- **web:** Redial dead sockets when a suspended page resumes in [#6649](https://github.com/agent-of-empires/agent-of-empires/pull/6649) by [@athal7](https://github.com/athal7) ([`fddb33d`](https://github.com/agent-of-empires/agent-of-empires/commit/fddb33d6151003d6483cb8604de9e0e0791bd4e0))
- **web:** Raise contrast of secondary text in the dashboard in [#6823](https://github.com/agent-of-empires/agent-of-empires/pull/6823) by [@njbrake](https://github.com/njbrake) ([`a5bad4d`](https://github.com/agent-of-empires/agent-of-empires/commit/a5bad4dbd97a5a948882cf5220b294aa2bcc0efa))
- **tui:** Clear the registry error once the project registry reads again in [#6797](https://github.com/agent-of-empires/agent-of-empires/pull/6797) by [@cwrau](https://github.com/cwrau) ([`d8a9b35`](https://github.com/agent-of-empires/agent-of-empires/commit/d8a9b3524657ad4d93c4c39305fa372714095f87))
- **tui:** Keep vim l out of the suggestions pane in [#6752](https://github.com/agent-of-empires/agent-of-empires/pull/6752) by [@athal7](https://github.com/athal7) ([`653f27f`](https://github.com/agent-of-empires/agent-of-empires/commit/653f27f52b1918b7118a066dd960bd1f8c307dde))
- **web:** Link URLs an app breaks across rows in the phone terminal in [#6834](https://github.com/agent-of-empires/agent-of-empires/pull/6834) by [@njbrake](https://github.com/njbrake) ([`5468a52`](https://github.com/agent-of-empires/agent-of-empires/commit/5468a52696e5d45b9a55019caf60176b958785c9))
- **web:** Keep the installed iOS app's key row at the bottom with an input focused in [#6835](https://github.com/agent-of-empires/agent-of-empires/pull/6835) by [@njbrake](https://github.com/njbrake) ([`9b57073`](https://github.com/agent-of-empires/agent-of-empires/commit/9b57073e56b09180c3344ac88f210325988df8eb))
- **web:** Keep a user bubble's long code line inside its column in [#6832](https://github.com/agent-of-empires/agent-of-empires/pull/6832) by [@njbrake](https://github.com/njbrake) ([`146fc66`](https://github.com/agent-of-empires/agent-of-empires/commit/146fc6607faaa0ca814d4b9398d8615124e428d2))
- **tui:** Draw the sidebar's web link as a quiet hint, not a highlight in [#6860](https://github.com/agent-of-empires/agent-of-empires/pull/6860) by [@njbrake](https://github.com/njbrake) ([`be045a5`](https://github.com/agent-of-empires/agent-of-empires/commit/be045a5616d3af773efb9a580c831ee211f0cc90))


### Features

- **web:** The dashboard shows the Daemon's one grouping and sort in [#6040](https://github.com/agent-of-empires/agent-of-empires/pull/6040) by [@njbrake](https://github.com/njbrake) ([`2e95fc2`](https://github.com/agent-of-empires/agent-of-empires/commit/2e95fc246c051f2aa967e468ac74ef5441899d0d))
- **tui:** One Pin for every Client, replacing the TUI's Favorite in [#6053](https://github.com/agent-of-empires/agent-of-empires/pull/6053) by [@njbrake](https://github.com/njbrake) ([`a49dc73`](https://github.com/agent-of-empires/agent-of-empires/commit/a49dc737d2cf1cdd860901ac2caf30c5ba7045ee))
- **sidebar:** Finish the #5896 design round in View options and the TUI in [#6142](https://github.com/agent-of-empires/agent-of-empires/pull/6142) by [@njbrake](https://github.com/njbrake) ([`edab19d`](https://github.com/agent-of-empires/agent-of-empires/commit/edab19d916c60e5ebcc1685e895cb65b7aed52f4))
- **plugin-api:** Detection manifest prompt geometry and an aoe agents detect fixture command in [#6164](https://github.com/agent-of-empires/agent-of-empires/pull/6164) by [@Seluj78](https://github.com/Seluj78) ([`a32a0f4`](https://github.com/agent-of-empires/agent-of-empires/commit/a32a0f4520967fabda3ff4d8617a0443f2fabc5c))
- **plugin-api:** Host-to-worker provider calls (api_version 30) in [#6165](https://github.com/agent-of-empires/agent-of-empires/pull/6165) by [@Seluj78](https://github.com/Seluj78) ([`91ca5e0`](https://github.com/agent-of-empires/agent-of-empires/commit/91ca5e0fbd213b2814cc0ad93d17fc8217f5743b))
- **wizard:** Add an Issue text toggle to the session flow in [#6194](https://github.com/agent-of-empires/agent-of-empires/pull/6194) by [@Seluj78](https://github.com/Seluj78) ([`01f949b`](https://github.com/agent-of-empires/agent-of-empires/commit/01f949bda496f4af5a9e65b89743a3f77343cf27))
- **core:** Conditional diff base write with a per-target generation in [#6249](https://github.com/agent-of-empires/agent-of-empires/pull/6249) by [@Seluj78](https://github.com/Seluj78) ([`7443337`](https://github.com/agent-of-empires/agent-of-empires/commit/7443337a598b59381d393abd0e2623361a2fd5f4))
- **projects:** Make a project's agent the default for new sessions in [#6170](https://github.com/agent-of-empires/agent-of-empires/pull/6170) by [@athal7](https://github.com/athal7) ([`5ce48f2`](https://github.com/agent-of-empires/agent-of-empires/commit/5ce48f286b5946ac5865533956724dced5b0b51c))
- **suggestions:** Carry the item author through to the TUI and web in [#6317](https://github.com/agent-of-empires/agent-of-empires/pull/6317) by [@athal7](https://github.com/athal7) ([`803414e`](https://github.com/agent-of-empires/agent-of-empires/commit/803414ee56943e866624d5a1a78ed23060c2f386))
- **web:** Ask whether a switch to terminal continues the conversation in [#6211](https://github.com/agent-of-empires/agent-of-empires/pull/6211) by [@Seluj78](https://github.com/Seluj78) ([`1a3dc79`](https://github.com/agent-of-empires/agent-of-empires/commit/1a3dc79e55490915125039cbca5465c9a5ecbb31))
- **web:** Switch a terminal session's agent from the row menu in [#6248](https://github.com/agent-of-empires/agent-of-empires/pull/6248) by [@Seluj78](https://github.com/Seluj78) ([`4cf5d52`](https://github.com/agent-of-empires/agent-of-empires/commit/4cf5d52d7265dcd72d2943d97070c6b0e928ed4e))
- **acp:** Agent profiles from plugin declarations in [#6166](https://github.com/agent-of-empires/agent-of-empires/pull/6166) by [@Seluj78](https://github.com/Seluj78) ([`cb13b5e`](https://github.com/agent-of-empires/agent-of-empires/commit/cb13b5ea731e6846e5f7cd95119efcc1193ff1f8))
- **daemon:** Read the agent's mode line and send it as agent_mode in [#6505](https://github.com/agent-of-empires/agent-of-empires/pull/6505) by [@klubrake](https://github.com/klubrake) ([`2856895`](https://github.com/agent-of-empires/agent-of-empires/commit/285689535699183bec0cea0510fdf419673b94f8))
- **acp:** Cancel and stop only the turn a client names in [#6225](https://github.com/agent-of-empires/agent-of-empires/pull/6225) by [@Seluj78](https://github.com/Seluj78) ([`e9fa5d3`](https://github.com/agent-of-empires/agent-of-empires/commit/e9fa5d30df01418962652ce3789f07fd48b70e59))
- **acp:** Bind fs roots to the container-creation directory identity in [#6243](https://github.com/agent-of-empires/agent-of-empires/pull/6243) by [@Seluj78](https://github.com/Seluj78) ([`011b6d4`](https://github.com/agent-of-empires/agent-of-empires/commit/011b6d4ef612cf421af5aaaf5df03a56b5d9e14c))
- **acp:** Default a new Session's view by selected Agent in [#6583](https://github.com/agent-of-empires/agent-of-empires/pull/6583) by [@athal7](https://github.com/athal7) ([`5423450`](https://github.com/agent-of-empires/agent-of-empires/commit/542345041f1a697c94d19e35caced9d252c672c4))
- **serve:** Start the Daemon in the background by default in [#6525](https://github.com/agent-of-empires/agent-of-empires/pull/6525) by [@njbrake](https://github.com/njbrake) ([`f43a547`](https://github.com/agent-of-empires/agent-of-empires/commit/f43a5470561b3c80f1416616dc6a8dc3646d8170))
- **suggestions:** Dismiss a suggestion for one trigger or for good in [#6607](https://github.com/agent-of-empires/agent-of-empires/pull/6607) by [@athal7](https://github.com/athal7) ([`2bff18b`](https://github.com/agent-of-empires/agent-of-empires/commit/2bff18bb8a76b4ee49119ee46a7df15908613611))
- **plugin-api:** Let agent integrations declare blocked markers in [#6267](https://github.com/agent-of-empires/agent-of-empires/pull/6267) by [@athal7](https://github.com/athal7) ([`59ae2f6`](https://github.com/agent-of-empires/agent-of-empires/commit/59ae2f6e1224592572774c8de4fc543ad8d2ceec))
- **setup:** Add a first-session step and a first-run record shared with the TUI in [#6318](https://github.com/agent-of-empires/agent-of-empires/pull/6318) by [@njbrake](https://github.com/njbrake) ([`340b8da`](https://github.com/agent-of-empires/agent-of-empires/commit/340b8daa1f509f2d338442ce2d6eb0a9066911ac))
- **plugin-api:** Let a plugin contribute an ACP agent through agent_integrations in [#6168](https://github.com/agent-of-empires/agent-of-empires/pull/6168) by [@Seluj78](https://github.com/Seluj78) ([`f27ae55`](https://github.com/agent-of-empires/agent-of-empires/commit/f27ae55bd8d42e6a4373ad490caf9df38246d7de))
- **acp:** Record status and exit code for background tasks in [#6219](https://github.com/agent-of-empires/agent-of-empires/pull/6219) by [@Seluj78](https://github.com/Seluj78) ([`8eccd7a`](https://github.com/agent-of-empires/agent-of-empires/commit/8eccd7a57e642c9fd7cf5a027b5f6576cf6de7ab))
- **acp:** Send an agent's free-text option labels on its profile in [#6578](https://github.com/agent-of-empires/agent-of-empires/pull/6578) by [@klubrake](https://github.com/klubrake) ([`b5afd11`](https://github.com/agent-of-empires/agent-of-empires/commit/b5afd11f25fdf2b3411bcb44a6fc7345e0d90507))
- **web:** A Type in terminal button; keys go straight to the agent in [#6650](https://github.com/agent-of-empires/agent-of-empires/pull/6650) by [@klubrake](https://github.com/klubrake) ([`014a438`](https://github.com/agent-of-empires/agent-of-empires/commit/014a438945042904383ff31e47030ff57faa036b))
- **web:** Add Cycle mode to the phone Session menu in [#6659](https://github.com/agent-of-empires/agent-of-empires/pull/6659) by [@klubrake](https://github.com/klubrake) ([`68bea35`](https://github.com/agent-of-empires/agent-of-empires/commit/68bea354075beaa79a07398ae4c626aa525190ca))
- **web:** Move the arrow joystick into the bottom row in [#6695](https://github.com/agent-of-empires/agent-of-empires/pull/6695) by [@klubrake](https://github.com/klubrake) ([`6064e0a`](https://github.com/agent-of-empires/agent-of-empires/commit/6064e0a6d36a4b607a4f963315284701df860966))
- **tui:** A one-question welcome, and Enter opens live mode for everyone (Open a Session with: Tmux switches back) in [#6319](https://github.com/agent-of-empires/agent-of-empires/pull/6319) by [@njbrake](https://github.com/njbrake) ([`caeb0c2`](https://github.com/agent-of-empires/agent-of-empires/commit/caeb0c2fa5db90f9fef9548b1896f06b62c66fa7))
- **mcp:** Log in to OAuth-protected MCP servers in [#6610](https://github.com/agent-of-empires/agent-of-empires/pull/6610) by [@cwrau](https://github.com/cwrau) ([`9168868`](https://github.com/agent-of-empires/agent-of-empires/commit/91688680da688806ff9a3ba07acd2b7f245d19d7))
- **acp:** Open-link card for URL-mode elicitation in [#6197](https://github.com/agent-of-empires/agent-of-empires/pull/6197) by [@Seluj78](https://github.com/Seluj78) ([`316e475`](https://github.com/agent-of-empires/agent-of-empires/commit/316e4752b90ee4c6f8df69d5b858e5c3beb35f63))
- **web:** Keep a Compose draft per Session terminal, with minimize and discard in [#6710](https://github.com/agent-of-empires/agent-of-empires/pull/6710) by [@klubrake](https://github.com/klubrake) ([`105449f`](https://github.com/agent-of-empires/agent-of-empires/commit/105449f2e8a0831b9095632b93c4409cbc8abac7))
- **mcp:** Scope each session's aoe tools by an mcp.access level in [#6611](https://github.com/agent-of-empires/agent-of-empires/pull/6611) by [@cwrau](https://github.com/cwrau) ([`e7179d2`](https://github.com/agent-of-empires/agent-of-empires/commit/e7179d2471350ecc9eb7583616f3fc9d5eb0c794))
- **hooks:** Approve status hooks from aoe serve and the dashboard in [#6523](https://github.com/agent-of-empires/agent-of-empires/pull/6523) by [@njbrake](https://github.com/njbrake) ([`d673e03`](https://github.com/agent-of-empires/agent-of-empires/commit/d673e03da7aecae07a14d45ba1dffc238e808611))
- **web:** Open the keyboard when Enter picks a free-text option in [#6696](https://github.com/agent-of-empires/agent-of-empires/pull/6696) by [@klubrake](https://github.com/klubrake) ([`57e7e8f`](https://github.com/agent-of-empires/agent-of-empires/commit/57e7e8f33a2fda871edcfee6d8c1d5d693d7746a))
- **web:** First run opens New Session instead of a setup wizard in [#6527](https://github.com/agent-of-empires/agent-of-empires/pull/6527) by [@njbrake](https://github.com/njbrake) ([`b096a89`](https://github.com/agent-of-empires/agent-of-empires/commit/b096a891d2fd0fb559b6b8fd7814b3995fb258a3))
- **web:** A calmer first screen without the tour, empty sections or counts in [#6524](https://github.com/agent-of-empires/agent-of-empires/pull/6524) by [@njbrake](https://github.com/njbrake) ([`42cf71b`](https://github.com/agent-of-empires/agent-of-empires/commit/42cf71b58b9120f1423c4f6d97611762a8432cb5))
- **web:** A New Session form with labelled Project and Agent rows that opens the Session as soon as it exists in [#6526](https://github.com/agent-of-empires/agent-of-empires/pull/6526) by [@njbrake](https://github.com/njbrake) ([`e4c07c2`](https://github.com/agent-of-empires/agent-of-empires/commit/e4c07c241e7d59720d2d366beb63b02e4b3b6c5d))
- **web:** Install a missing ACP adapter from the New Session form in [#6528](https://github.com/agent-of-empires/agent-of-empires/pull/6528) by [@njbrake](https://github.com/njbrake) ([`910757b`](https://github.com/agent-of-empires/agent-of-empires/commit/910757b048730a9be04c8666293e2feb77cfbacc))
- **tui:** A New Session dialog that asks only for folder and agent, folding the rest under More options in [#6543](https://github.com/agent-of-empires/agent-of-empires/pull/6543) by [@njbrake](https://github.com/njbrake) ([`a69e278`](https://github.com/agent-of-empires/agent-of-empires/commit/a69e27856fe4575b0c1a9dc0eb93f810f45d2c42))
- **tui:** Give the add-project form the calmer #6736 layout in [#6763](https://github.com/agent-of-empires/agent-of-empires/pull/6763) by [@klubrake](https://github.com/klubrake) ([`99c31b1`](https://github.com/agent-of-empires/agent-of-empires/commit/99c31b199467f4e360a0dc2282a54f9b0d6570df))
- **tui:** Pick a project from the new session path row in [#6753](https://github.com/agent-of-empires/agent-of-empires/pull/6753) by [@athal7](https://github.com/athal7) ([`616e3d6`](https://github.com/agent-of-empires/agent-of-empires/commit/616e3d67f5fc1c773f6a048347ee279d55bcfc3b))
- **web:** Match github.com's desktop text sizes in [#6801](https://github.com/agent-of-empires/agent-of-empires/pull/6801) by [@njbrake](https://github.com/njbrake) ([`10d07f5`](https://github.com/agent-of-empires/agent-of-empires/commit/10d07f50a93222b534beb432308196794b73995f))
- **web:** Apply the picked font to the whole dashboard in [#6803](https://github.com/agent-of-empires/agent-of-empires/pull/6803) by [@njbrake](https://github.com/njbrake) ([`11a5221`](https://github.com/agent-of-empires/agent-of-empires/commit/11a522119465a055c055acdf554602eef7f8ade3))
- **web:** Render Nerd Font icons with any font in [#6805](https://github.com/agent-of-empires/agent-of-empires/pull/6805) by [@njbrake](https://github.com/njbrake) ([`ec25174`](https://github.com/agent-of-empires/agent-of-empires/commit/ec251748b03610cffe827a816684fd920f9566f3))
- **plugin:** Cap auto-started sessions in flight per project in [#6614](https://github.com/agent-of-empires/agent-of-empires/pull/6614) by [@athal7](https://github.com/athal7) ([`7234046`](https://github.com/agent-of-empires/agent-of-empires/commit/7234046625f54c28bc41afe5ff57341d212f3b74))
- **web:** Head plugin pages with the app header, as Settings is in [#6836](https://github.com/agent-of-empires/agent-of-empires/pull/6836) by [@njbrake](https://github.com/njbrake) ([`d4ec298`](https://github.com/agent-of-empires/agent-of-empires/commit/d4ec2988158baedfe6f6a2e433a89b25a0f8b814))
- **web:** Put plugin home panes first on the dashboard home in [#6840](https://github.com/agent-of-empires/agent-of-empires/pull/6840) by [@njbrake](https://github.com/njbrake) ([`fe4cda6`](https://github.com/agent-of-empires/agent-of-empires/commit/fe4cda6a36738b74d75f7e25205d6daf0190d1fe))
- **web:** List plugin pages in the phone session drawer in [#6839](https://github.com/agent-of-empires/agent-of-empires/pull/6839) by [@njbrake](https://github.com/njbrake) ([`3983a4b`](https://github.com/agent-of-empires/agent-of-empires/commit/3983a4b087de07cec55b533a4024dc3a195bee51))
- **server:** Report the daemon's OS in /api/about in [#6821](https://github.com/agent-of-empires/agent-of-empires/pull/6821) by [@klubrake](https://github.com/klubrake) ([`4e628d3`](https://github.com/agent-of-empires/agent-of-empires/commit/4e628d3721d1b2e4ebbec78b17270f5638934a4e))
- **tui:** Link to the web dashboard from the sidebar header, title the preview by session in [#6846](https://github.com/agent-of-empires/agent-of-empires/pull/6846) by [@njbrake](https://github.com/njbrake) ([`4e49fa7`](https://github.com/agent-of-empires/agent-of-empires/commit/4e49fa781915aaebf63a2d1bd8d653a15f109ecb))
- **tui:** Show Title on the New Session dialog without unfolding More options in [#6861](https://github.com/agent-of-empires/agent-of-empires/pull/6861) by [@njbrake](https://github.com/njbrake) ([`25d40c8`](https://github.com/agent-of-empires/agent-of-empires/commit/25d40c8f1d89de2cae23bc204373478693566d02))
- **web:** Open the New Session form with More options folded in [#6862](https://github.com/agent-of-empires/agent-of-empires/pull/6862) by [@njbrake](https://github.com/njbrake) ([`af85e24`](https://github.com/agent-of-empires/agent-of-empires/commit/af85e24aa47c60c458b3773021fdfd31c0b2f781))


### Performance

- **acp:** Merge a replayed transcript snapshot in one pass in [#6684](https://github.com/agent-of-empires/agent-of-empires/pull/6684) by [@athal7](https://github.com/athal7) ([`a3b3fca`](https://github.com/agent-of-empires/agent-of-empires/commit/a3b3fca97d9b31d62bf185ef40324ab5b05b8200))
- **acp:** Keep only the newest TurnStarted row past the retention cutoff in [#6683](https://github.com/agent-of-empires/agent-of-empires/pull/6683) by [@JoaoAnt42](https://github.com/JoaoAnt42) ([`af05870`](https://github.com/agent-of-empires/agent-of-empires/commit/af05870e29c91ab87fd0b351aaa414691d726d4f))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.27.0...v1.28.0

## [1.27.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.27.0) - 2026-12-05


### Bug Fixes

- **sound:** Play built-in sounds from the daemon and the dashboard in [#6069](https://github.com/agent-of-empires/agent-of-empires/pull/6069) by [@njbrake](https://github.com/njbrake) ([`ac75b2f`](https://github.com/agent-of-empires/agent-of-empires/commit/ac75b2f9339fe7afef059a4d7ca59e3506c65751))
- **web:** Keep a resumed background sub-agent running in the pane and card in [#6031](https://github.com/agent-of-empires/agent-of-empires/pull/6031) by [@Seluj78](https://github.com/Seluj78) ([`c5c9d6e`](https://github.com/agent-of-empires/agent-of-empires/commit/c5c9d6ea449dd7ab662905d06a589fc3a83b479e))
- **acp:** Park on every account-level limit and read the reset from its status text in [#5843](https://github.com/agent-of-empires/agent-of-empires/pull/5843) by [@cwrau](https://github.com/cwrau) ([`34b73f2`](https://github.com/agent-of-empires/agent-of-empires/commit/34b73f29e52a017ea3f70fae5f9eaa1d76145b52))
- **tui:** Snooze sessions from the list in any sort in [#6095](https://github.com/agent-of-empires/agent-of-empires/pull/6095) by [@athal7](https://github.com/athal7) ([`e834fbb`](https://github.com/agent-of-empires/agent-of-empires/commit/e834fbbc33b5787d1b61bd05c9c6fd0c3b57364a))
- **suggestions:** Review follow-ups from #5599 and suggested sessions polish in [#6081](https://github.com/agent-of-empires/agent-of-empires/pull/6081) by [@Seluj78](https://github.com/Seluj78) ([`42b3c54`](https://github.com/agent-of-empires/agent-of-empires/commit/42b3c54400ebe23dc3196e7458bc08a9eed987b8))
- **tui:** Let the keyboard reach all of a settings row taller than the panel in [#6118](https://github.com/agent-of-empires/agent-of-empires/pull/6118) by [@njbrake](https://github.com/njbrake) ([`3a85e72`](https://github.com/agent-of-empires/agent-of-empires/commit/3a85e72415f471f4d1179ec76161491c0c4b8e20))
- **server:** Refuse a terminal send that would merge with a person's draft in [#6016](https://github.com/agent-of-empires/agent-of-empires/pull/6016) by [@klubrake](https://github.com/klubrake) ([`269dcab`](https://github.com/agent-of-empires/agent-of-empires/commit/269dcab9f4a8aa413991fe33e463106ffcd03842))
- **acp:** Park agent turns that end on the usage limit in [#6054](https://github.com/agent-of-empires/agent-of-empires/pull/6054) by [@njbrake](https://github.com/njbrake) ([`13db8d1`](https://github.com/agent-of-empires/agent-of-empires/commit/13db8d17ca3065f0185743c412149cadfde7eaac))
- **session:** Keep a branch another live worktree holds instead of failing purge in [#6094](https://github.com/agent-of-empires/agent-of-empires/pull/6094) by [@Seluj78](https://github.com/Seluj78) ([`dbc61b5`](https://github.com/agent-of-empires/agent-of-empires/commit/dbc61b56be22891d229601f37eab4a75beec3db9))
- **session:** Stop a sandboxed restart's old launch in its container in [#5858](https://github.com/agent-of-empires/agent-of-empires/pull/5858) by [@klubrake](https://github.com/klubrake) ([`098cbd1`](https://github.com/agent-of-empires/agent-of-empires/commit/098cbd1b41971c1603a71f8413df30710eba22d6))
- **web:** Focus the mobile drawer after opening in [#6176](https://github.com/agent-of-empires/agent-of-empires/pull/6176) by [@jerome-benoit](https://github.com/jerome-benoit) ([`16eda19`](https://github.com/agent-of-empires/agent-of-empires/commit/16eda191d1dc126cefef6896102ee483d2ad874c))
- **web:** Cap the phone overflow menu to the viewport width in [#6137](https://github.com/agent-of-empires/agent-of-empires/pull/6137) by [@Seluj78](https://github.com/Seluj78) ([`a0a34e5`](https://github.com/agent-of-empires/agent-of-empires/commit/a0a34e557ac7b71c043c9aa8c94e7804488b7bf0))
- **acp:** Treat custom tools executing as claude as transcript-resumable in [#5952](https://github.com/agent-of-empires/agent-of-empires/pull/5952) by [@Seluj78](https://github.com/Seluj78) ([`767f036`](https://github.com/agent-of-empires/agent-of-empires/commit/767f036d177f74fe83129047050af032b6578843))
- **release:** Let release-plz handle aoe-daemon-client, new since v1.26.0 in [#6187](https://github.com/agent-of-empires/agent-of-empires/pull/6187) by [@njbrake](https://github.com/njbrake) ([`355d27b`](https://github.com/agent-of-empires/agent-of-empires/commit/355d27b467f32bd09a7f4ebaf5cc62aa1e67930b))
- **server:** Re-arm the live grid when a tab inherits the size lock in [#6186](https://github.com/agent-of-empires/agent-of-empires/pull/6186) by [@Seluj78](https://github.com/Seluj78) ([`244bf82`](https://github.com/agent-of-empires/agent-of-empires/commit/244bf82c4286795f0340f4c0c8a0589334d1ab48))
- **containers:** Gate launch_stop test helpers to Linux in [#6233](https://github.com/agent-of-empires/agent-of-empires/pull/6233) by [@njbrake](https://github.com/njbrake) ([`0649db6`](https://github.com/agent-of-empires/agent-of-empires/commit/0649db66612a7625091e0de2ba89255f6b7d72c5))
- **daemon:** Recognize renamed release binary, report socket overflow in [#6115](https://github.com/agent-of-empires/agent-of-empires/pull/6115) by [@Seluj78](https://github.com/Seluj78) ([`06ea9f3`](https://github.com/agent-of-empires/agent-of-empires/commit/06ea9f3590428dc73958c66d6a4b4f9de5bbaf29))
- **web:** Deflake four web tests with causal waits and a stale queue list guard in [#6220](https://github.com/agent-of-empires/agent-of-empires/pull/6220) by [@Seluj78](https://github.com/Seluj78) ([`cbd14f3`](https://github.com/agent-of-empires/agent-of-empires/commit/cbd14f34987a42ef1c89d7e2c17bf553bf59d9f8))
- **plugin:** Report why a provider integration report is unusable in [#6201](https://github.com/agent-of-empires/agent-of-empires/pull/6201) by [@athal7](https://github.com/athal7) ([`c368623`](https://github.com/agent-of-empires/agent-of-empires/commit/c368623bcc6206e448bb0899085deb376aa4a4d8))
- **serve:** Check the Funnel port before restart and use CLI wording in --status in [#6207](https://github.com/agent-of-empires/agent-of-empires/pull/6207) by [@Seluj78](https://github.com/Seluj78) ([`f50b15c`](https://github.com/agent-of-empires/agent-of-empires/commit/f50b15ce7be0d3113146ee2e50db9a4a1ff3390f))
- **web:** Do not ensure a trashed terminal session in [#6213](https://github.com/agent-of-empires/agent-of-empires/pull/6213) by [@Seluj78](https://github.com/Seluj78) ([`6759104`](https://github.com/agent-of-empires/agent-of-empires/commit/6759104617a73f7689a9ed4eaeb7cd887d750c7c))
- **tui:** Rebind a profile store recreated between snapshots in [#6178](https://github.com/agent-of-empires/agent-of-empires/pull/6178) by [@njbrake](https://github.com/njbrake) ([`08c29d3`](https://github.com/agent-of-empires/agent-of-empires/commit/08c29d339167d6d6406e78982888c62ff7ae34b0))
- **tui:** Keep refused and buffered prompts as visible drafts in [#6190](https://github.com/agent-of-empires/agent-of-empires/pull/6190) by [@Seluj78](https://github.com/Seluj78) ([`65e0ad1`](https://github.com/agent-of-empires/agent-of-empires/commit/65e0ad1ed59e7955fef96d7a8e44837b15af6141))
- **web:** Small dashboard fixes for toasts, settings rows and send comments in [#6218](https://github.com/agent-of-empires/agent-of-empires/pull/6218) by [@Seluj78](https://github.com/Seluj78) ([`beb3d44`](https://github.com/agent-of-empires/agent-of-empires/commit/beb3d44de34a03a374b14dc26c795b9227a4a3e4))
- **mcp:** Keep the sending session on prompts between sessions in [#6188](https://github.com/agent-of-empires/agent-of-empires/pull/6188) by [@Seluj78](https://github.com/Seluj78) ([`f80442e`](https://github.com/agent-of-empires/agent-of-empires/commit/f80442eab881e1a9f323db951c54ea02a81121b8))
- **mcp:** Require per-request protocol metadata on /mcp in [#6239](https://github.com/agent-of-empires/agent-of-empires/pull/6239) by [@cwrau](https://github.com/cwrau) ([`0a6888e`](https://github.com/agent-of-empires/agent-of-empires/commit/0a6888e024feea9ffc6812ff8a689176231797f5))
- **plugin:** Bound host requests queued to a stalled worker and skip abandoned ones in [#6189](https://github.com/agent-of-empires/agent-of-empires/pull/6189) by [@Seluj78](https://github.com/Seluj78) ([`3627c2a`](https://github.com/agent-of-empires/agent-of-empires/commit/3627c2ae9aab229515a94ab66a949e76f7cdcdd9))
- **acp:** Stop-fenced prompts, fork refusal codes and unknown startup causes in [#6224](https://github.com/agent-of-empires/agent-of-empires/pull/6224) by [@Seluj78](https://github.com/Seluj78) ([`a771035`](https://github.com/agent-of-empires/agent-of-empires/commit/a771035bddc8ed9cec7d55d7069e18f144a40872))
- **web:** Keep the iOS keyboard up in paired shells in [#6255](https://github.com/agent-of-empires/agent-of-empires/pull/6255) by [@njbrake](https://github.com/njbrake) ([`689436e`](https://github.com/agent-of-empires/agent-of-empires/commit/689436e23dfd5b985679f6cdede5ffd901e1bd90))
- **web:** List a Group named after its repository under the repo header in [#6252](https://github.com/agent-of-empires/agent-of-empires/pull/6252) by [@njbrake](https://github.com/njbrake) ([`03e30ec`](https://github.com/agent-of-empires/agent-of-empires/commit/03e30eca19e9fda323661da941cb9dd04cf48ee1))
- **tui:** Keep the composed text when a send is refused before delivery in [#6245](https://github.com/agent-of-empires/agent-of-empires/pull/6245) by [@klubrake](https://github.com/klubrake) ([`0549448`](https://github.com/agent-of-empires/agent-of-empires/commit/0549448926b82c3a42eb74c15c1f1d85fd2906f7))
- **server:** Hold the profile namespace through settings saves in [#6097](https://github.com/agent-of-empires/agent-of-empires/pull/6097) by [@klubrake](https://github.com/klubrake) ([`af4d3de`](https://github.com/agent-of-empires/agent-of-empires/commit/af4d3dece653f9983393dfbfeec74cc6d22bd228))
- **tui:** Fence VT rearm after native access revocation in [#6026](https://github.com/agent-of-empires/agent-of-empires/pull/6026) by [@jerome-benoit](https://github.com/jerome-benoit) ([`119fb71`](https://github.com/agent-of-empires/agent-of-empires/commit/119fb715f4209e438c76eb5206842e92abfe9ed0))
- **web:** Give each coverage-matrix surface its own id, and reject repeats in [#6313](https://github.com/agent-of-empires/agent-of-empires/pull/6313) by [@klubrake](https://github.com/klubrake) ([`0d4b2e3`](https://github.com/agent-of-empires/agent-of-empires/commit/0d4b2e399e342e2e7b2859249bd42d6a64f664d3))
- **daemon:** Recapture the pane after a status rule install in [#6309](https://github.com/agent-of-empires/agent-of-empires/pull/6309) by [@Seluj78](https://github.com/Seluj78) ([`6ce5986`](https://github.com/agent-of-empires/agent-of-empires/commit/6ce59863d842003c7e4f919c7d0ea33970b0ab73))
- **process:** Create the staging seccomp memfd with a raw syscall in [#6298](https://github.com/agent-of-empires/agent-of-empires/pull/6298) by [@Seluj78](https://github.com/Seluj78) ([`4dffc12`](https://github.com/agent-of-empires/agent-of-empires/commit/4dffc1277e000908be91763d377d37a89ce1d889))
- **tui:** Offer the link's prompt when a first prompt is not delivered in [#6303](https://github.com/agent-of-empires/agent-of-empires/pull/6303) by [@athal7](https://github.com/athal7) ([`4c03f57`](https://github.com/agent-of-empires/agent-of-empires/commit/4c03f5708293938a22fcb183dbdb5d28ddfcb112))
- **session:** Type a first prompt into an agent with no ready marker in [#6312](https://github.com/agent-of-empires/agent-of-empires/pull/6312) by [@athal7](https://github.com/athal7) ([`ffbfba6`](https://github.com/agent-of-empires/agent-of-empires/commit/ffbfba6f97e783b5a7ebc7c22c0e29ff8ad42d13))
- **sandbox:** Skip .in_use markers when seeding the Claude agent store in [#6305](https://github.com/agent-of-empires/agent-of-empires/pull/6305) by [@cwrau](https://github.com/cwrau) ([`94568cf`](https://github.com/agent-of-empires/agent-of-empires/commit/94568cffd93890d4629a341744825e7f36f9c58e))
- **acp:** Fail fast with exit status when the runner dies before its control socket in [#6397](https://github.com/agent-of-empires/agent-of-empires/pull/6397) by [@cwrau](https://github.com/cwrau) ([`6402aeb`](https://github.com/agent-of-empires/agent-of-empires/commit/6402aeb21c4e39e4eb26fee651ed5c0d9bb6c274))
- **containers:** Size the stop wait to the sleep step the container has in [#6260](https://github.com/agent-of-empires/agent-of-empires/pull/6260) by [@cwrau](https://github.com/cwrau) ([`8200d1c`](https://github.com/agent-of-empires/agent-of-empires/commit/8200d1c0dc4e932c4ed7c298071cc3962ce5bcb1))
- **test:** Restore fixture permissions and reap the fake daemon on panic in [#6404](https://github.com/agent-of-empires/agent-of-empires/pull/6404) by [@Seluj78](https://github.com/Seluj78) ([`7e24439`](https://github.com/agent-of-empires/agent-of-empires/commit/7e24439e12ee26c04862637c85adc28dbec82e8b))
- **tui:** Scroll the suggested sessions pane with the wheel in [#6359](https://github.com/agent-of-empires/agent-of-empires/pull/6359) by [@athal7](https://github.com/athal7) ([`be9409e`](https://github.com/agent-of-empires/agent-of-empires/commit/be9409ea205230d4d569342c172f149976b1072e))
- **acp:** Embed aoeMeta and fix three audit bugs in [#6353](https://github.com/agent-of-empires/agent-of-empires/pull/6353) by [@Seluj78](https://github.com/Seluj78) ([`b61c878`](https://github.com/agent-of-empires/agent-of-empires/commit/b61c87844b321f9fde771f0d34c4f7dac6ab766a))
- **tui:** Keep an opted-out Yolo when the form picks the agent in [#6416](https://github.com/agent-of-empires/agent-of-empires/pull/6416) by [@klubrake](https://github.com/klubrake) ([`18d6466`](https://github.com/agent-of-empires/agent-of-empires/commit/18d646629d719fcbdaf194c1a3687179e525b208))
- **tmux:** Give every pane capture a deadline in [#6322](https://github.com/agent-of-empires/agent-of-empires/pull/6322) by [@klubrake](https://github.com/klubrake) ([`efa5fe0`](https://github.com/agent-of-empires/agent-of-empires/commit/efa5fe0c2f84d26be221b3eb193b157f8cf4c8fc))
- **server:** Show Starting while a Structured view Retry starts the Agent in [#5921](https://github.com/agent-of-empires/agent-of-empires/pull/5921) by [@klubrake](https://github.com/klubrake) ([`3c16606`](https://github.com/agent-of-empires/agent-of-empires/commit/3c16606f3eac7080d263edc9e3405443d2488dea))
- **web:** An Idle entered from Stopped or Starting plays no idle sound in [#6183](https://github.com/agent-of-empires/agent-of-empires/pull/6183) by [@klubrake](https://github.com/klubrake) ([`53b1c43`](https://github.com/agent-of-empires/agent-of-empires/commit/53b1c43ba23254676497da800bb30880b1a33927))
- **tui:** Keep a send's text when native interaction drops or it's superseded in [#6355](https://github.com/agent-of-empires/agent-of-empires/pull/6355) by [@klubrake](https://github.com/klubrake) ([`415f32f`](https://github.com/agent-of-empires/agent-of-empires/commit/415f32f734cde5b06474339399fb1c5f358a2d7b))
- **process:** Stop what a terminated member forks after the tree's snapshot in [#6331](https://github.com/agent-of-empires/agent-of-empires/pull/6331) by [@klubrake](https://github.com/klubrake) ([`c57520a`](https://github.com/agent-of-empires/agent-of-empires/commit/c57520a5fbfe0ab839e300a9f951bdc9da8688c6))
- **web:** Say why Structured view can't be used in the New Session wizard, and how to fix it in [#6314](https://github.com/agent-of-empires/agent-of-empires/pull/6314) by [@klubrake](https://github.com/klubrake) ([`e6fe342`](https://github.com/agent-of-empires/agent-of-empires/commit/e6fe342349eae8db47cb6b972b5fb54ed3ed4fc0))
- **server:** Hold the profile namespace until blocking work ends in [#6244](https://github.com/agent-of-empires/agent-of-empires/pull/6244) by [@klubrake](https://github.com/klubrake) ([`21ccef8`](https://github.com/agent-of-empires/agent-of-empires/commit/21ccef86b155bba8d90ac7c91be00ce880702dc4))
- **serve:** Serve the status websocket in CityHall mode and pin Group header drag to Custom in [#6302](https://github.com/agent-of-empires/agent-of-empires/pull/6302) by [@Seluj78](https://github.com/Seluj78) ([`23c70f1`](https://github.com/agent-of-empires/agent-of-empires/commit/23c70f1f88c18c77f9a953f886c619e519998f0e))
- **ci:** Keep the self-merge guard current and pass it outside the self-merge lane in [#6455](https://github.com/agent-of-empires/agent-of-empires/pull/6455) by [@njbrake](https://github.com/njbrake) ([`4e3210d`](https://github.com/agent-of-empires/agent-of-empires/commit/4e3210d23d0e9186b6edbabcd16e4b724929c8d3))
- **acp:** Show protocol versions as numbers, and give an older adapter its install command in [#6321](https://github.com/agent-of-empires/agent-of-empires/pull/6321) by [@klubrake](https://github.com/klubrake) ([`cca2434`](https://github.com/agent-of-empires/agent-of-empires/commit/cca24347fa76f4e0ff336a3325090bbbabc52486))
- **ci:** Opt into the self-merge lane by label and re-run the guard on current code in [#6466](https://github.com/agent-of-empires/agent-of-empires/pull/6466) by [@njbrake](https://github.com/njbrake) ([`6d0f07e`](https://github.com/agent-of-empires/agent-of-empires/commit/6d0f07ebabd3530bb6f3a271c54b8685e3bd7cc4))
- **web:** Reconcile ACP queue hydration after clearQueue in [#6290](https://github.com/agent-of-empires/agent-of-empires/pull/6290) by [@aloneangel45](https://github.com/aloneangel45) ([`a93302c`](https://github.com/agent-of-empires/agent-of-empires/commit/a93302c09d7589ae349c59df8c829b5301cc7517))
- **web:** Ignore trashed sessions when ordering the Snoozed & archived footer in [#6078](https://github.com/agent-of-empires/agent-of-empires/pull/6078) by [@NieZhuZhu](https://github.com/NieZhuZhu) ([`b5ba87b`](https://github.com/agent-of-empires/agent-of-empires/commit/b5ba87bf0c393482771a1cce11c6b1ece0537742))
- **cli:** Reuse the saved port for daemon autostart in [#6117](https://github.com/agent-of-empires/agent-of-empires/pull/6117) by [@iyuzhang](https://github.com/iyuzhang) ([`cdefd75`](https://github.com/agent-of-empires/agent-of-empires/commit/cdefd757f2698bea2781979ad5c43308580c7ace))
- **web:** Keep streaming code blocks out of highlight cache and document pending-prompt persistence in [#6079](https://github.com/agent-of-empires/agent-of-empires/pull/6079) by [@NieZhuZhu](https://github.com/NieZhuZhu) ([`2763091`](https://github.com/agent-of-empires/agent-of-empires/commit/2763091611b399b50bcdd775629279a83e666a61))
- **web:** Give every settings search row a destination, and drop a reveal on later navigation in [#6408](https://github.com/agent-of-empires/agent-of-empires/pull/6408) by [@klubrake](https://github.com/klubrake) ([`738dbab`](https://github.com/agent-of-empires/agent-of-empires/commit/738dbabb260f793b4525ac0b8e155f34d0856e38))
- Keep fork intent, bound integration warnings (#6091, #6277) in [#6308](https://github.com/agent-of-empires/agent-of-empires/pull/6308) by [@Seluj78](https://github.com/Seluj78) ([`fba7422`](https://github.com/agent-of-empires/agent-of-empires/commit/fba7422cf43fc304309ecb081297fa786b42d883))
- **acp:** Continue the interrupted prompt after an account failover in [#6464](https://github.com/agent-of-empires/agent-of-empires/pull/6464) by [@cwrau](https://github.com/cwrau) ([`f2cef6d`](https://github.com/agent-of-empires/agent-of-empires/commit/f2cef6d77c3b2c263682437d8c05b90f47f115f0))
- **web:** Say how to edit a queued message, and make each queued-row control a 32px target in [#6506](https://github.com/agent-of-empires/agent-of-empires/pull/6506) by [@klubrake](https://github.com/klubrake) ([`bb77cc8`](https://github.com/agent-of-empires/agent-of-empires/commit/bb77cc81d5ad66c2689b77558aef3dbd5e6c2edf))
- **acp:** Start a quota notice after Agent text on its own line in [#6511](https://github.com/agent-of-empires/agent-of-empires/pull/6511) by [@klubrake](https://github.com/klubrake) ([`23ee648`](https://github.com/agent-of-empires/agent-of-empires/commit/23ee6489c3a30380c979f939a381cc0d270caf15))
- **ci:** Re-check the self-merge guard on CodeRabbit summary edits and per PR in [#6488](https://github.com/agent-of-empires/agent-of-empires/pull/6488) by [@njbrake](https://github.com/njbrake) ([`76b2443`](https://github.com/agent-of-empires/agent-of-empires/commit/76b2443ea040015025a7a71d47dca4aff0b8af51))
- **server:** Report an update command that works with update checks off in [#6538](https://github.com/agent-of-empires/agent-of-empires/pull/6538) by [@cwrau](https://github.com/cwrau) ([`353f7c9`](https://github.com/agent-of-empires/agent-of-empires/commit/353f7c90d55c91b37f2c9ce3c75f6e6ec3bb528f))
- **web:** Queued strip review follow-ups and a touch-only edit hint in [#6521](https://github.com/agent-of-empires/agent-of-empires/pull/6521) by [@klubrake](https://github.com/klubrake) ([`e447d4a`](https://github.com/agent-of-empires/agent-of-empires/commit/e447d4a2ee5542967846dcae4d159e6f4936cffe))
- **suggestions:** Sweep auto start as soon as it is turned on in [#6502](https://github.com/agent-of-empires/agent-of-empires/pull/6502) by [@athal7](https://github.com/athal7) ([`7da8b0d`](https://github.com/agent-of-empires/agent-of-empires/commit/7da8b0ddec5afdf2f7153ecd09468acc89fcbdfe))
- **web:** Bound session list refreshes in [#6493](https://github.com/agent-of-empires/agent-of-empires/pull/6493) by [@Oscar-Williams](https://github.com/Oscar-Williams) ([`1608ca5`](https://github.com/agent-of-empires/agent-of-empires/commit/1608ca5e0290f17994707f737bcf67306b2c0c75))
- **web:** Add a Retry button when diff file contents fail to load in [#6486](https://github.com/agent-of-empires/agent-of-empires/pull/6486) by [@cwrau](https://github.com/cwrau) ([`66ba66f`](https://github.com/agent-of-empires/agent-of-empires/commit/66ba66f3ee7ffa385beee19efb680aeaa0c35e6e))
- **web:** Keep ?session= on plugin pages, guard randomUUID, and add write-path tests in [#6482](https://github.com/agent-of-empires/agent-of-empires/pull/6482) by [@Seluj78](https://github.com/Seluj78) ([`7bf130a`](https://github.com/agent-of-empires/agent-of-empires/commit/7bf130a4fac812fa39fe2f7b79ad43268c4bc0d8))
- **ci:** Read guard check suites per head so the sweep fits GraphQL limits in [#6545](https://github.com/agent-of-empires/agent-of-empires/pull/6545) by [@njbrake](https://github.com/njbrake) ([`5ad6c0b`](https://github.com/agent-of-empires/agent-of-empires/commit/5ad6c0ba83e8e538b90fc5dbc2a6d8526b0191c0))
- **ci:** Name approval-only guard failures "Waiting for code-owner approval" in [#6554](https://github.com/agent-of-empires/agent-of-empires/pull/6554) by [@njbrake](https://github.com/njbrake) ([`fb93445`](https://github.com/agent-of-empires/agent-of-empires/commit/fb93445194c02e73906037260b709545435cc473))
- **acp:** Check a stored resume and start the sandbox before a Terminal switch (#5713, #5673) in [#6307](https://github.com/agent-of-empires/agent-of-empires/pull/6307) by [@Seluj78](https://github.com/Seluj78) ([`0a3c587`](https://github.com/agent-of-empires/agent-of-empires/commit/0a3c587b14c558ecbfae52cdc7fd5e6c540dec2f))
- **web:** Say which side an adapter error needs updated, and offer Terminal view in [#6320](https://github.com/agent-of-empires/agent-of-empires/pull/6320) by [@klubrake](https://github.com/klubrake) ([`02a1f57`](https://github.com/agent-of-empires/agent-of-empires/commit/02a1f5757a848f972cbdeedd4a7350843a435706))
- **tui:** Show when a structured session is working in [#6553](https://github.com/agent-of-empires/agent-of-empires/pull/6553) by [@athal7](https://github.com/athal7) ([`80a0001`](https://github.com/agent-of-empires/agent-of-empires/commit/80a0001f2f568bc83752d18e0cd97385fbb2e622))
- **session:** Stop a sandboxed Claude resuming a conversation id its container never wrote in [#6059](https://github.com/agent-of-empires/agent-of-empires/pull/6059) by [@klubrake](https://github.com/klubrake) ([`d6ce4ad`](https://github.com/agent-of-empires/agent-of-empires/commit/d6ce4ade284774040ef58aa5d1af91601e1d2f57))
- **web:** Keep Compose in the typing bar while the key row is hidden in [#6572](https://github.com/agent-of-empires/agent-of-empires/pull/6572) by [@njbrake](https://github.com/njbrake) ([`5541bd0`](https://github.com/agent-of-empires/agent-of-empires/commit/5541bd0a9f106a1d027895885c90d63f1e915b09))
- Notify maintainers of pending queue handoffs in [#6571](https://github.com/agent-of-empires/agent-of-empires/pull/6571) by [@jerome-benoit](https://github.com/jerome-benoit) ([`dd2e1cd`](https://github.com/agent-of-empires/agent-of-empires/commit/dd2e1cd40a802558cff97188ade11ce66c4efd78))
- **ci:** Separate approval waits from run failures in [#6580](https://github.com/agent-of-empires/agent-of-empires/pull/6580) by [@jerome-benoit](https://github.com/jerome-benoit) ([`fe55d8f`](https://github.com/agent-of-empires/agent-of-empires/commit/fe55d8f62b14a7ac78670a0712cafa739cec1be5))


### Features

- **website:** Add llms.txt, llms-full.txt and raw markdown docs in [#6043](https://github.com/agent-of-empires/agent-of-empires/pull/6043) by [@Seluj78](https://github.com/Seluj78) ([`d9bb5f3`](https://github.com/agent-of-empires/agent-of-empires/commit/d9bb5f38e9f72c628d5ad5eb9b7ee1429112ba67))
- **acp:** Show Codex native subagents in the Sub agents pane in [#6057](https://github.com/agent-of-empires/agent-of-empires/pull/6057) by [@njbrake](https://github.com/njbrake) ([`c5b67f9`](https://github.com/agent-of-empires/agent-of-empires/commit/c5b67f96846d8b1867dc115b18b20809bec10b7d))
- **web:** Widen the structured view column on wide screens in [#6052](https://github.com/agent-of-empires/agent-of-empires/pull/6052) by [@tessl-app[bot]](https://github.com/tessl-app[bot]) ([`af9aa4b`](https://github.com/agent-of-empires/agent-of-empires/commit/af9aa4b2de2a5963219d98e2a1ad327003b381c9))
- **tui:** Fold snoozed sessions into the hide-stopped filter in [#6066](https://github.com/agent-of-empires/agent-of-empires/pull/6066) by [@athal7](https://github.com/athal7) ([`075578a`](https://github.com/agent-of-empires/agent-of-empires/commit/075578a5d477d3c21c713a0bd527466571de0c92))
- **suggestions:** Core store, host handlers and HTTP API in [#5595](https://github.com/agent-of-empires/agent-of-empires/pull/5595) by [@Seluj78](https://github.com/Seluj78) ([`4b19aa0`](https://github.com/agent-of-empires/agent-of-empires/commit/4b19aa05b39328782f42ff4c09cf42df7869bbb4))
- **web:** Suggested sessions dashboard, settings and guide in [#5599](https://github.com/agent-of-empires/agent-of-empires/pull/5599) by [@Seluj78](https://github.com/Seluj78) ([`83161f1`](https://github.com/agent-of-empires/agent-of-empires/commit/83161f1c5ef7c095681f3498338a3fbb25c0dc03))
- **tui:** Suggested sessions view, Suggested group and one-line prompt in [#5600](https://github.com/agent-of-empires/agent-of-empires/pull/5600) by [@Seluj78](https://github.com/Seluj78) ([`956d130`](https://github.com/agent-of-empires/agent-of-empires/commit/956d1300783ca24ee07453abb95e842dac386c91))
- **sandbox:** Add a Log in dialog and TUI action for the sandbox login in [#5813](https://github.com/agent-of-empires/agent-of-empires/pull/5813) by [@cwrau](https://github.com/cwrau) ([`43fd953`](https://github.com/agent-of-empires/agent-of-empires/commit/43fd9534d1ae670987bad7a1f1f01cabc6d3f6fc))
- **plugin:** Let plugins register MCP servers that the daemon serves in [#5342](https://github.com/agent-of-empires/agent-of-empires/pull/5342) by [@cwrau](https://github.com/cwrau) ([`0c94d12`](https://github.com/agent-of-empires/agent-of-empires/commit/0c94d12103e1d77db85a651de33f864fb23fd87a))
- **web:** Add playwright showcase video pipeline in [#6082](https://github.com/agent-of-empires/agent-of-empires/pull/6082) by [@Seluj78](https://github.com/Seluj78) ([`07f8890`](https://github.com/agent-of-empires/agent-of-empires/commit/07f8890e78d117ae25deadbbe7cd11608751db82))
- **session:** Fork OMP terminal sessions with omp --fork in [#6089](https://github.com/agent-of-empires/agent-of-empires/pull/6089) by [@leo-fresha](https://github.com/leo-fresha) ([`9867c77`](https://github.com/agent-of-empires/agent-of-empires/commit/9867c77a686afd4d3cf03fc7408eed4c3f1df261))
- **plugin-api:** Nest plugin commands under manifest command groups in [#6096](https://github.com/agent-of-empires/agent-of-empires/pull/6096) by [@athal7](https://github.com/athal7) ([`0186ba2`](https://github.com/agent-of-empires/agent-of-empires/commit/0186ba2d9f184804d1e1ebc0863121d536412241))
- **tui:** Configurable home and live-mode keys via [keybinds] in [#6055](https://github.com/agent-of-empires/agent-of-empires/pull/6055) by [@njbrake](https://github.com/njbrake) ([`129df2b`](https://github.com/agent-of-empires/agent-of-empires/commit/129df2b1e7e312491b54303d2fceb38541fb71de))
- **web:** Session-bound terminal tabs, a review panel, and a Claude Code style dashboard in [#6048](https://github.com/agent-of-empires/agent-of-empires/pull/6048) by [@njbrake](https://github.com/njbrake) ([`f8428cd`](https://github.com/agent-of-empires/agent-of-empires/commit/f8428cdc89f912b7aabf1b41b3fbb52c282b6f38))
- **acp:** Supervisor launches plugin proxies with launch config and failure policy in [#6104](https://github.com/agent-of-empires/agent-of-empires/pull/6104) by [@Seluj78](https://github.com/Seluj78) ([`cb24a9e`](https://github.com/agent-of-empires/agent-of-empires/commit/cb24a9e2557faa4522ec587864dba7e2f8febfa6))
- **plugin-api:** Declare hook config and folder trust writers on agent integrations in [#6103](https://github.com/agent-of-empires/agent-of-empires/pull/6103) by [@Seluj78](https://github.com/Seluj78) ([`158281a`](https://github.com/agent-of-empires/agent-of-empires/commit/158281af542ee048234d5a6b76b41a34da5dafe2))
- **serve:** Serialize the agent profile and delete the web mirror in [#6102](https://github.com/agent-of-empires/agent-of-empires/pull/6102) by [@Seluj78](https://github.com/Seluj78) ([`58bdfed`](https://github.com/agent-of-empires/agent-of-empires/commit/58bdfedfbd53626350c8ea8a1da68f474804d95b))
- **tui:** Two groupings and two sorts that never reorder themselves in [#6036](https://github.com/agent-of-empires/agent-of-empires/pull/6036) by [@njbrake](https://github.com/njbrake) ([`a4dd495`](https://github.com/agent-of-empires/agent-of-empires/commit/a4dd495550c5e481809c28889641714d71cd978e))
- **server:** The Daemon owns the sidebar grouping and sort in [#6037](https://github.com/agent-of-empires/agent-of-empires/pull/6037) by [@njbrake](https://github.com/njbrake) ([`e6b89d3`](https://github.com/agent-of-empires/agent-of-empires/commit/e6b89d3890bae2e8a338e46950575cc9171dec90))
- **server:** One Custom order shared by every Client in [#6038](https://github.com/agent-of-empires/agent-of-empires/pull/6038) by [@njbrake](https://github.com/njbrake) ([`479ee43`](https://github.com/agent-of-empires/agent-of-empires/commit/479ee4341941cfa325ac7db568dcc8ff2f202131))
- **tui:** Show what needs you without reordering the list by [@njbrake](https://github.com/njbrake) ([`e3aca77`](https://github.com/agent-of-empires/agent-of-empires/commit/e3aca77e947c68586666d6f99bce7c782099e0db))
- **acp:** Lifecycle primitives for background tasks, workflows and wakeups in [#6119](https://github.com/agent-of-empires/agent-of-empires/pull/6119) by [@Seluj78](https://github.com/Seluj78) ([`2fb9165`](https://github.com/agent-of-empires/agent-of-empires/commit/2fb916543d3160ad40c48532b3ab7e7b1f44c11f))
- **plugin:** Render lazy panes on demand instead of pushing them in [#5354](https://github.com/agent-of-empires/agent-of-empires/pull/5354) by [@cwrau](https://github.com/cwrau) ([`e244b84`](https://github.com/agent-of-empires/agent-of-empires/commit/e244b84572ae222beb631305d11872f5931b53ee))
- **web:** The dashboard shows the Daemon's one grouping and sort in [#6040](https://github.com/agent-of-empires/agent-of-empires/pull/6040) by [@njbrake](https://github.com/njbrake) ([`2e95fc2`](https://github.com/agent-of-empires/agent-of-empires/commit/2e95fc246c051f2aa967e468ac74ef5441899d0d))
- **tui:** One Pin for every Client, replacing the TUI's Favorite in [#6053](https://github.com/agent-of-empires/agent-of-empires/pull/6053) by [@njbrake](https://github.com/njbrake) ([`a49dc73`](https://github.com/agent-of-empires/agent-of-empires/commit/a49dc737d2cf1cdd860901ac2caf30c5ba7045ee))
- **sidebar:** Finish the #5896 design round in View options and the TUI in [#6142](https://github.com/agent-of-empires/agent-of-empires/pull/6142) by [@njbrake](https://github.com/njbrake) ([`edab19d`](https://github.com/agent-of-empires/agent-of-empires/commit/edab19d916c60e5ebcc1685e895cb65b7aed52f4))
- **web:** J/k and a focus frame for keyboard session switching in [#6242](https://github.com/agent-of-empires/agent-of-empires/pull/6242) by [@Seluj78](https://github.com/Seluj78) ([`ed04f74`](https://github.com/agent-of-empires/agent-of-empires/commit/ed04f740c30a3efa68e47c6c8fc14943a2cc665d))
- **plugin-api:** Detection manifest prompt geometry and an aoe agents detect fixture command in [#6164](https://github.com/agent-of-empires/agent-of-empires/pull/6164) by [@Seluj78](https://github.com/Seluj78) ([`a32a0f4`](https://github.com/agent-of-empires/agent-of-empires/commit/a32a0f4520967fabda3ff4d8617a0443f2fabc5c))
- **plugin-api:** Host-to-worker provider calls (api_version 30) in [#6165](https://github.com/agent-of-empires/agent-of-empires/pull/6165) by [@Seluj78](https://github.com/Seluj78) ([`91ca5e0`](https://github.com/agent-of-empires/agent-of-empires/commit/91ca5e0fbd213b2814cc0ad93d17fc8217f5743b))
- **wizard:** Add an Issue text toggle to the session flow in [#6194](https://github.com/agent-of-empires/agent-of-empires/pull/6194) by [@Seluj78](https://github.com/Seluj78) ([`01f949b`](https://github.com/agent-of-empires/agent-of-empires/commit/01f949bda496f4af5a9e65b89743a3f77343cf27))
- **tui:** Flag a Daemon on another aoe version as Outdated in [#6202](https://github.com/agent-of-empires/agent-of-empires/pull/6202) by [@Seluj78](https://github.com/Seluj78) ([`a2abebd`](https://github.com/agent-of-empires/agent-of-empires/commit/a2abebdf80a4a30b835b66e6481f70293a34521c))
- **serve:** Persist tunnel settings for Daemon autostart in [#6203](https://github.com/agent-of-empires/agent-of-empires/pull/6203) by [@Seluj78](https://github.com/Seluj78) ([`0164ab9`](https://github.com/agent-of-empires/agent-of-empires/commit/0164ab92a97a6a59055a1366ec34c919bd68d9a5))
- **core:** Conditional diff base write with a per-target generation in [#6249](https://github.com/agent-of-empires/agent-of-empires/pull/6249) by [@Seluj78](https://github.com/Seluj78) ([`7443337`](https://github.com/agent-of-empires/agent-of-empires/commit/7443337a598b59381d393abd0e2623361a2fd5f4))
- **plugin-api:** Let agent integrations declare ready markers in [#6158](https://github.com/agent-of-empires/agent-of-empires/pull/6158) by [@athal7](https://github.com/athal7) ([`892cedb`](https://github.com/agent-of-empires/agent-of-empires/commit/892cedbd7a7c8d1429e7014f9a5e7fcbf976305b))
- **serve:** Add --tailnet and label tailnet-only URLs in Remote Access in [#6250](https://github.com/agent-of-empires/agent-of-empires/pull/6250) by [@Seluj78](https://github.com/Seluj78) ([`a615545`](https://github.com/agent-of-empires/agent-of-empires/commit/a6155459aba05b675cdad6958947a0d8c37a7854))
- **xtask:** Pin new featured plugin releases in the release PR in [#6177](https://github.com/agent-of-empires/agent-of-empires/pull/6177) by [@athal7](https://github.com/athal7) ([`dc1d9a9`](https://github.com/agent-of-empires/agent-of-empires/commit/dc1d9a906fae5c11f13f5d7ed11f32b023cbe415))
- **update:** Aoe update --channel and --version to switch or pin nightlies in [#6138](https://github.com/agent-of-empires/agent-of-empires/pull/6138) by [@Seluj78](https://github.com/Seluj78) ([`fa6f943`](https://github.com/agent-of-empires/agent-of-empires/commit/fa6f943164aade8d4acf3cffcb75ae635675776b))
- **plugin:** Add sessions.last_turn.get RPC behind session.transcript.read in [#6238](https://github.com/agent-of-empires/agent-of-empires/pull/6238) by [@cwrau](https://github.com/cwrau) ([`ad34613`](https://github.com/agent-of-empires/agent-of-empires/commit/ad346131d7646ddaad9bb72c1d209fc77e5f21d3))
- **projects:** Make a project's agent the default for new sessions in [#6170](https://github.com/agent-of-empires/agent-of-empires/pull/6170) by [@athal7](https://github.com/athal7) ([`5ce48f2`](https://github.com/agent-of-empires/agent-of-empires/commit/5ce48f286b5946ac5865533956724dced5b0b51c))
- **web:** Let plugin pages open a session in a new tab via openSession newTab in [#6270](https://github.com/agent-of-empires/agent-of-empires/pull/6270) by [@cwrau](https://github.com/cwrau) ([`34d6109`](https://github.com/agent-of-empires/agent-of-empires/commit/34d6109a90e0ca7b1ebccc01816424af1dc4995f))
- **plugin-api:** Demote claude to a bundled fallback and gate fallback takeover to reserved namespaces in [#6123](https://github.com/agent-of-empires/agent-of-empires/pull/6123) by [@Seluj78](https://github.com/Seluj78) ([`c22dd8c`](https://github.com/agent-of-empires/agent-of-empires/commit/c22dd8c35320384e17f68bf62a5e50556acd9819))
- **serve:** Watch the --tailnet route and flag Funnel-on or route-lost in [#6304](https://github.com/agent-of-empires/agent-of-empires/pull/6304) by [@Seluj78](https://github.com/Seluj78) ([`eb3ce5e`](https://github.com/agent-of-empires/agent-of-empires/commit/eb3ce5e2e4df7423a32a46e0c02737435687c19c))
- **tui:** Show a status glyph on each suggested session in [#6300](https://github.com/agent-of-empires/agent-of-empires/pull/6300) by [@athal7](https://github.com/athal7) ([`0538ec4`](https://github.com/agent-of-empires/agent-of-empires/commit/0538ec4a670f6ca5b4a2a2f960770cfeb4f88004))
- **tui:** Browse suggested sessions with tab in [#6330](https://github.com/agent-of-empires/agent-of-empires/pull/6330) by [@athal7](https://github.com/athal7) ([`b2b69a5`](https://github.com/agent-of-empires/agent-of-empires/commit/b2b69a5cdec19f3687d18910ae6553307e4d413b))
- **plugins:** Pin plugin-reminders 0.1.1 in featured.toml in [#6327](https://github.com/agent-of-empires/agent-of-empires/pull/6327) by [@athal7](https://github.com/athal7) ([`90e66f2`](https://github.com/agent-of-empires/agent-of-empires/commit/90e66f2c9c1bac0e4f6f92296b55fa96e7637840))
- **suggestions:** Carry the item author through to the TUI and web in [#6317](https://github.com/agent-of-empires/agent-of-empires/pull/6317) by [@athal7](https://github.com/athal7) ([`803414e`](https://github.com/agent-of-empires/agent-of-empires/commit/803414ee56943e866624d5a1a78ed23060c2f386))
- **cityhall:** Register MCP servers from the config bundle in [#6241](https://github.com/agent-of-empires/agent-of-empires/pull/6241) by [@Seluj78](https://github.com/Seluj78) ([`ec8cb81`](https://github.com/agent-of-empires/agent-of-empires/commit/ec8cb8157617b0e6ee0690e619c56a1d89600c3a))
- **web:** Search every settings page, with synonyms and where each hit lives in [#6407](https://github.com/agent-of-empires/agent-of-empires/pull/6407) by [@klubrake](https://github.com/klubrake) ([`a3dd59f`](https://github.com/agent-of-empires/agent-of-empires/commit/a3dd59fda9b817b4ae69deec20a674d16dfe67bd))
- **web:** Ask whether a switch to terminal continues the conversation in [#6211](https://github.com/agent-of-empires/agent-of-empires/pull/6211) by [@Seluj78](https://github.com/Seluj78) ([`1a3dc79`](https://github.com/agent-of-empires/agent-of-empires/commit/1a3dc79e55490915125039cbca5465c9a5ecbb31))
- **web:** Count settings search results and show a no-results state in [#6417](https://github.com/agent-of-empires/agent-of-empires/pull/6417) by [@klubrake](https://github.com/klubrake) ([`e2a8737`](https://github.com/agent-of-empires/agent-of-empires/commit/e2a87377fc38a55b8e009075ba61d7f50689f417))
- **web:** Show sandbox image pull progress, with Cancel and a top-bar chip in [#5940](https://github.com/agent-of-empires/agent-of-empires/pull/5940) by [@klubrake](https://github.com/klubrake) ([`eaa2260`](https://github.com/agent-of-empires/agent-of-empires/commit/eaa22602b83fbf949649fb3e05d2ca97a4c3ba5d))
- **web:** Long-press the arrow joystick to move it to either side and remember the spot in [#6444](https://github.com/agent-of-empires/agent-of-empires/pull/6444) by [@klubrake](https://github.com/klubrake) ([`6311318`](https://github.com/agent-of-empires/agent-of-empires/commit/63113186d012d624dc6227ef6e0604b5b3d82ac9))
- **web:** Switch a terminal session's agent from the row menu in [#6248](https://github.com/agent-of-empires/agent-of-empires/pull/6248) by [@Seluj78](https://github.com/Seluj78) ([`4cf5d52`](https://github.com/agent-of-empires/agent-of-empires/commit/4cf5d52d7265dcd72d2943d97070c6b0e928ed4e))
- **web:** Say how many Sessions the sidebar filter shows, with a Needs you count and an empty state in [#6478](https://github.com/agent-of-empires/agent-of-empires/pull/6478) by [@klubrake](https://github.com/klubrake) ([`b7c8fd5`](https://github.com/agent-of-empires/agent-of-empires/commit/b7c8fd5271ab6850772319bcc0adbbced4f1d85b))
- **mcp:** Give sessions the aoe server with a scoped credential in [#6507](https://github.com/agent-of-empires/agent-of-empires/pull/6507) by [@cwrau](https://github.com/cwrau) ([`80187d7`](https://github.com/agent-of-empires/agent-of-empires/commit/80187d72d5b230be91205f9e54e15a879da5d75c))
- **cli:** Open the dashboard in the browser when aoe serve starts locally in [#6519](https://github.com/agent-of-empires/agent-of-empires/pull/6519) by [@njbrake](https://github.com/njbrake) ([`52bd6f2`](https://github.com/agent-of-empires/agent-of-empires/commit/52bd6f27b626552768249195d2a8a5369dd9f73f))
- **web:** Count Sessions in sidebar group headers, on the filter line's basis in [#6522](https://github.com/agent-of-empires/agent-of-empires/pull/6522) by [@klubrake](https://github.com/klubrake) ([`15eee85`](https://github.com/agent-of-empires/agent-of-empires/commit/15eee85ddf9ba0583cc76f9081bb084dfed36ab7))
- **web:** A phone typing bar that opens the keyboard and shows the line being typed in [#6470](https://github.com/agent-of-empires/agent-of-empires/pull/6470) by [@klubrake](https://github.com/klubrake) ([`09fcebc`](https://github.com/agent-of-empires/agent-of-empires/commit/09fcebc3795a76eb26ab883b876b863321146797))
- **web:** Say "Live updates are delayed" in the header when the status stream is down in [#6443](https://github.com/agent-of-empires/agent-of-empires/pull/6443) by [@klubrake](https://github.com/klubrake) ([`35252c1`](https://github.com/agent-of-empires/agent-of-empires/commit/35252c110f73f11c1b0758aa7db5d4ee3deafa74))
- **web:** Make Sessions waiting for you stand out in the sidebar in [#6445](https://github.com/agent-of-empires/agent-of-empires/pull/6445) by [@klubrake](https://github.com/klubrake) ([`677fcd6`](https://github.com/agent-of-empires/agent-of-empires/commit/677fcd6ffb23b6f4bf6a7610f1bff63d890685da))
- **acp:** Agent profiles from plugin declarations in [#6166](https://github.com/agent-of-empires/agent-of-empires/pull/6166) by [@Seluj78](https://github.com/Seluj78) ([`cb13b5e`](https://github.com/agent-of-empires/agent-of-empires/commit/cb13b5ea731e6846e5f7cd95119efcc1193ff1f8))
- **web:** A sidebar Filter menu for Status, Agent and Project in [#6552](https://github.com/agent-of-empires/agent-of-empires/pull/6552) by [@klubrake](https://github.com/klubrake) ([`daa429e`](https://github.com/agent-of-empires/agent-of-empires/commit/daa429ee2717301e342ce0ce4bb2f1354c492eff))
- **web:** Open compose from the phone typing bar, not the key row in [#6558](https://github.com/agent-of-empires/agent-of-empires/pull/6558) by [@njbrake](https://github.com/njbrake) ([`bfda691`](https://github.com/agent-of-empires/agent-of-empires/commit/bfda6915fb0b650e573106f5d76084a081004d80))
- **session:** Default instructions for a structured session's first prompt in [#6234](https://github.com/agent-of-empires/agent-of-empires/pull/6234) by [@Seluj78](https://github.com/Seluj78) ([`7c52e82`](https://github.com/agent-of-empires/agent-of-empires/commit/7c52e8270687689065ecdd967c8b3f568a41c4e6))
- **daemon:** Read the agent's mode line and send it as agent_mode in [#6505](https://github.com/agent-of-empires/agent-of-empires/pull/6505) by [@klubrake](https://github.com/klubrake) ([`2856895`](https://github.com/agent-of-empires/agent-of-empires/commit/285689535699183bec0cea0510fdf419673b94f8))
- **web:** Open a Session's actions from a ⋯ on its sidebar row in [#6449](https://github.com/agent-of-empires/agent-of-empires/pull/6449) by [@klubrake](https://github.com/klubrake) ([`4e47719`](https://github.com/agent-of-empires/agent-of-empires/commit/4e477191b9c63863b827c0292c20c8df74db4b2f))
- **web:** A Key bar setting to show the phone key row only with the keyboard in [#6471](https://github.com/agent-of-empires/agent-of-empires/pull/6471) by [@klubrake](https://github.com/klubrake) ([`4d4be84`](https://github.com/agent-of-empires/agent-of-empires/commit/4d4be84d8dd5d83778e5ef0bbf891a991654d7c5))
- **acp:** Make the Otari quickstart the default structured path in [#5935](https://github.com/agent-of-empires/agent-of-empires/pull/5935) by [@athal7](https://github.com/athal7) ([`d99e0a6`](https://github.com/agent-of-empires/agent-of-empires/commit/d99e0a61935280fd8912b6999726f7cacec4e59d))
- **web:** The sidebar's list options button says the view in its name, with no dot in [#6568](https://github.com/agent-of-empires/agent-of-empires/pull/6568) by [@klubrake](https://github.com/klubrake) ([`1492950`](https://github.com/agent-of-empires/agent-of-empires/commit/14929505dfd5b40925b887f9fa9a3c7e5beeba4e))
- **plugin:** Capture an agent session id from the plugin hook sidecar in [#6060](https://github.com/agent-of-empires/agent-of-empires/pull/6060) by [@athal7](https://github.com/athal7) ([`9b058bb`](https://github.com/agent-of-empires/agent-of-empires/commit/9b058bbed4f3de312e38890ee8308df4307de173))


### Performance

- **web:** Make Files editor disk-change polling cheap in [#6192](https://github.com/agent-of-empires/agent-of-empires/pull/6192) by [@Seluj78](https://github.com/Seluj78) ([`3f3d13b`](https://github.com/agent-of-empires/agent-of-empires/commit/3f3d13b87740b82bc605ae05ec8b5ff6f1eb46c9))
- **acp:** Skip no-op reduced_state frames and idle timer projections in [#6217](https://github.com/agent-of-empires/agent-of-empires/pull/6217) by [@Seluj78](https://github.com/Seluj78) ([`c949e89`](https://github.com/agent-of-empires/agent-of-empires/commit/c949e89c3627a7547d465d0752a532cdca8f7f8d))
- **daemon:** Stop re-forking and re-parsing on idle status ticks in [#6209](https://github.com/agent-of-empires/agent-of-empires/pull/6209) by [@Seluj78](https://github.com/Seluj78) ([`9d4f891`](https://github.com/agent-of-empires/agent-of-empires/commit/9d4f891052aba08393789ba90b96221af1872ecf))
- **web:** Compress assets, lazy-load more views, keep row identities in [#6216](https://github.com/agent-of-empires/agent-of-empires/pull/6216) by [@Seluj78](https://github.com/Seluj78) ([`7e17cc3`](https://github.com/agent-of-empires/agent-of-empires/commit/7e17cc393295a91ac50b4cf53432bafe181a4a9b))
- Draw the structured view only on change and cache the dashboard diff list in [#6200](https://github.com/agent-of-empires/agent-of-empires/pull/6200) by [@Seluj78](https://github.com/Seluj78) ([`3147a1c`](https://github.com/agent-of-empires/agent-of-empires/commit/3147a1c25808b9bdf00a20c83632a2e4c91d1232))
- **sandbox-login:** Keep login credential I/O off Tokio workers and reuse config per pass in [#6354](https://github.com/agent-of-empires/agent-of-empires/pull/6354) by [@Seluj78](https://github.com/Seluj78) ([`409924a`](https://github.com/agent-of-empires/agent-of-empires/commit/409924aefa35fc8e2388b6c7d460c1be0268a76c))
- **daemon:** Stop per-runner file watching and idle shell-tab polling in [#6210](https://github.com/agent-of-empires/agent-of-empires/pull/6210) by [@Seluj78](https://github.com/Seluj78) ([`c6c1490`](https://github.com/agent-of-empires/agent-of-empires/commit/c6c1490980819c54f226054a7745bf4d169f59d1))


### Security

- **serve:** Read the serve passphrase from stdin in [#6461](https://github.com/agent-of-empires/agent-of-empires/pull/6461) by [@Seluj78](https://github.com/Seluj78) ([`59fc4bd`](https://github.com/agent-of-empires/agent-of-empires/commit/59fc4bd90725d6651a126f437c9603280228e5dc))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.26.0...v1.27.0

## [1.26.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.26.0) - 2026-11-25


### Bug Fixes

- **serve:** Require --behind-proxy for --auth none in [#5781](https://github.com/agent-of-empires/agent-of-empires/pull/5781) by [@Seluj78](https://github.com/Seluj78) ([`ea1dc80`](https://github.com/agent-of-empires/agent-of-empires/commit/ea1dc80afef067798080a68de5bdaa01b14ae45b))
- **tui:** Update bar keys act only on the line on screen in [#5773](https://github.com/agent-of-empires/agent-of-empires/pull/5773) by [@klubrake](https://github.com/klubrake) ([`1351d8d`](https://github.com/agent-of-empires/agent-of-empires/commit/1351d8de48dd6de2114185cee434025a597a27ff))
- **tmux:** Read tmux queries with the UTF-8 flag in [#5852](https://github.com/agent-of-empires/agent-of-empires/pull/5852) by [@klubrake](https://github.com/klubrake) ([`92fedad`](https://github.com/agent-of-empires/agent-of-empires/commit/92fedad089c3771c3078d96402a6ea23d12ee577))
- **tui:** Make the live-send chord act as attach on a structured row in [#5815](https://github.com/agent-of-empires/agent-of-empires/pull/5815) by [@athal7](https://github.com/athal7) ([`26f8d25`](https://github.com/agent-of-empires/agent-of-empires/commit/26f8d25153621aeac762514a4c97d94b6f334d0b))
- **acp:** Keep the connection when the agent rejects a prompt in [#5864](https://github.com/agent-of-empires/agent-of-empires/pull/5864) by [@njbrake](https://github.com/njbrake) ([`b47a466`](https://github.com/agent-of-empires/agent-of-empires/commit/b47a466c1c026bc535d67fdd576b83f73919ca5e))
- **acp:** Opt into plan operations so cleared plans leave the plan strip in [#5734](https://github.com/agent-of-empires/agent-of-empires/pull/5734) by [@njbrake](https://github.com/njbrake) ([`aae582d`](https://github.com/agent-of-empires/agent-of-empires/commit/aae582dbf049e9f8ba63c6893b647d0f437b946a))
- **mcp:** Keep wait_for waiting when the turn-end query fails in [#5872](https://github.com/agent-of-empires/agent-of-empires/pull/5872) by [@Seluj78](https://github.com/Seluj78) ([`593655e`](https://github.com/agent-of-empires/agent-of-empires/commit/593655e09152071597a86a8e8f0554c49100615b))
- **sandbox:** Reject bind-mount and escaping entries in volume_ignores in [#5775](https://github.com/agent-of-empires/agent-of-empires/pull/5775) by [@Seluj78](https://github.com/Seluj78) ([`5e65308`](https://github.com/agent-of-empires/agent-of-empires/commit/5e65308fab6a1beda861cf7ff6e4775b104d4ddb))
- **acp:** Keep the daemon token out of sandboxed MCP forwarding in [#5776](https://github.com/agent-of-empires/agent-of-empires/pull/5776) by [@Seluj78](https://github.com/Seluj78) ([`0b557f2`](https://github.com/agent-of-empires/agent-of-empires/commit/0b557f26949f49c4c0939a8c89d195c5cb921cd3))
- **events:** Create event logs owner-only in [#5774](https://github.com/agent-of-empires/agent-of-empires/pull/5774) by [@Seluj78](https://github.com/Seluj78) ([`eefb8a1`](https://github.com/agent-of-empires/agent-of-empires/commit/eefb8a1def19c1251eca18f08a73d5d47a72723c))
- **migrations:** Let v048 validate a linked sessions.json in [#5874](https://github.com/agent-of-empires/agent-of-empires/pull/5874) by [@Seluj78](https://github.com/Seluj78) ([`3e101d5`](https://github.com/agent-of-empires/agent-of-empires/commit/3e101d5a5ca3d2db9e665bb1f978eebdd4043e84))
- **tui:** Pressing R again in Connections opens the Web dashboard in [#5832](https://github.com/agent-of-empires/agent-of-empires/pull/5832) by [@klubrake](https://github.com/klubrake) ([`1e4c41e`](https://github.com/agent-of-empires/agent-of-empires/commit/1e4c41e59d39b8453da74119e3d318f467143a77))
- **migrations:** Skip mounted children when sweeping the legacy hook dir in [#5876](https://github.com/agent-of-empires/agent-of-empires/pull/5876) by [@cwrau](https://github.com/cwrau) ([`050ced5`](https://github.com/agent-of-empires/agent-of-empires/commit/050ced5880b847317e0820dad32a600dd033c4b7))
- **process:** Read a group scan's process stats as bytes in [#5890](https://github.com/agent-of-empires/agent-of-empires/pull/5890) by [@klubrake](https://github.com/klubrake) ([`c46c237`](https://github.com/agent-of-empires/agent-of-empires/commit/c46c237c21da4bf6f8cd044ef5ec821fbea03c52))
- **server:** Answer terminal auto-name with the session row in [#5785](https://github.com/agent-of-empires/agent-of-empires/pull/5785) by [@grepsedawk](https://github.com/grepsedawk) ([`4acc8fe`](https://github.com/agent-of-empires/agent-of-empires/commit/4acc8febcd54e41a93827a1512f69d221cacd0f0))
- **server:** Queue sandbox login notices so a burst cannot drop one in [#5886](https://github.com/agent-of-empires/agent-of-empires/pull/5886) by [@cwrau](https://github.com/cwrau) ([`4fce915`](https://github.com/agent-of-empires/agent-of-empires/commit/4fce915b435129734b5dbb0cbc41d7c5c17ad1a0))
- **acp:** Refuse Terminal switch when command session flag conflicts in [#5758](https://github.com/agent-of-empires/agent-of-empires/pull/5758) by [@klubrake](https://github.com/klubrake) ([`b0b4c0d`](https://github.com/agent-of-empires/agent-of-empires/commit/b0b4c0df91389f966b2f7db3a69646e8b74e07d7))
- **tmux:** Stop pinning sends to a failed VT channel's dead pane in [#5718](https://github.com/agent-of-empires/agent-of-empires/pull/5718) by [@markphilipp](https://github.com/markphilipp) ([`cfca1ca`](https://github.com/agent-of-empires/agent-of-empires/commit/cfca1cac89a30b32a822342b4a07ce949a73f623))
- **tui:** Attach live send to an alive pane whose status is unknown in [#5915](https://github.com/agent-of-empires/agent-of-empires/pull/5915) by [@athal7](https://github.com/athal7) ([`08946a2`](https://github.com/agent-of-empires/agent-of-empires/commit/08946a21cf50cf5a72ef9751c07faa0e159b1c0b))
- **migrations:** Accept an event log 40 symlinks away in v059 in [#5897](https://github.com/agent-of-empires/agent-of-empires/pull/5897) by [@klubrake](https://github.com/klubrake) ([`26448c0`](https://github.com/agent-of-empires/agent-of-empires/commit/26448c0b15db8614ff5790e4b4f50b06a150bd4c))
- **mcp:** Wrap whoami's result in an object so its outputSchema is one in [#5899](https://github.com/agent-of-empires/agent-of-empires/pull/5899) by [@klubrake](https://github.com/klubrake) ([`54619a5`](https://github.com/agent-of-empires/agent-of-empires/commit/54619a50c651d58364c31a7062f09f53d086428a))
- **settings:** Say what Let other apps control AoE allows in [#5811](https://github.com/agent-of-empires/agent-of-empires/pull/5811) by [@klubrake](https://github.com/klubrake) ([`9a8605b`](https://github.com/agent-of-empires/agent-of-empires/commit/9a8605bfc0662f6792433ca7fa3f08c394c347ec))
- Link liblzma statically in vendored builds in [#5918](https://github.com/agent-of-empires/agent-of-empires/pull/5918) by [@skalinets](https://github.com/skalinets) ([`cf14086`](https://github.com/agent-of-empires/agent-of-empires/commit/cf14086295f68c4d1347dbcdfa177b0fcf3901e5))
- **web:** Reject sandbox port mappings above 65535 in [#5933](https://github.com/agent-of-empires/agent-of-empires/pull/5933) by [@cwrau](https://github.com/cwrau) ([`e96028b`](https://github.com/agent-of-empires/agent-of-empires/commit/e96028ba63c8845357a088f04f707631443f0f61))
- **deps:** Update url for RUSTSEC-2026-0592 in [#5947](https://github.com/agent-of-empires/agent-of-empires/pull/5947) by [@klubrake](https://github.com/klubrake) ([`9f1bed1`](https://github.com/agent-of-empires/agent-of-empires/commit/9f1bed1ff8a4598db7ac2ea881bec5a93715e23c))
- **server:** Say why a create's latest-image pull failed, in the banner's words in [#5941](https://github.com/agent-of-empires/agent-of-empires/pull/5941) by [@klubrake](https://github.com/klubrake) ([`31786fe`](https://github.com/agent-of-empires/agent-of-empires/commit/31786fe9df43cc81f27fc02ce9e43be58fc49f1b))
- **web:** Show the highlighted slash and @ popover item in every theme in [#5908](https://github.com/agent-of-empires/agent-of-empires/pull/5908) by [@markphilipp](https://github.com/markphilipp) ([`d524a27`](https://github.com/agent-of-empires/agent-of-empires/commit/d524a273e3a911a977d371be1d491df0b5819b9a))
- **sessions:** Fence worker admission during purge in [#5842](https://github.com/agent-of-empires/agent-of-empires/pull/5842) by [@jerome-benoit](https://github.com/jerome-benoit) ([`8654aad`](https://github.com/agent-of-empires/agent-of-empires/commit/8654aadb37f86c313aab532e1a7befa110b38870))
- **sandbox:** Stop sandbox-written .git config and hooks running on the host in [#5777](https://github.com/agent-of-empires/agent-of-empires/pull/5777) by [@Seluj78](https://github.com/Seluj78) ([`43c8bda`](https://github.com/agent-of-empires/agent-of-empires/commit/43c8bdad266784b7bb9e42561ece71e387274ebc))
- **web:** Time out a hung update status poll so the hourly cadence resumes in [#5955](https://github.com/agent-of-empires/agent-of-empires/pull/5955) by [@cwrau](https://github.com/cwrau) ([`559bab7`](https://github.com/agent-of-empires/agent-of-empires/commit/559bab76bbc017f65e9a69dc7e84be271b7d39bb))
- Smooth first-run rough edges in the TUI, CLI and web in [#5943](https://github.com/agent-of-empires/agent-of-empires/pull/5943) by [@njbrake](https://github.com/njbrake) ([`221314d`](https://github.com/agent-of-empires/agent-of-empires/commit/221314d8bd5cc9bd49ee2f82b02ff2880f9f6076))
- **test:** Stop restart admission tests leaking sandbox containers in [#5971](https://github.com/agent-of-empires/agent-of-empires/pull/5971) by [@Seluj78](https://github.com/Seluj78) ([`9508ee4`](https://github.com/agent-of-empires/agent-of-empires/commit/9508ee4ef6a257043a6368d268172cbe7b2d0ffb))
- **cli:** Start a stopped structured worker from aoe acp restart in [#5951](https://github.com/agent-of-empires/agent-of-empires/pull/5951) by [@Seluj78](https://github.com/Seluj78) ([`63d07b0`](https://github.com/agent-of-empires/agent-of-empires/commit/63d07b083e734cf01ed2e092934a2f62992fc0f4))
- **plugin:** Bound pre-consent staging disk use in [#5759](https://github.com/agent-of-empires/agent-of-empires/pull/5759) by [@jerome-benoit](https://github.com/jerome-benoit) ([`c684cd2`](https://github.com/agent-of-empires/agent-of-empires/commit/c684cd290ffbe93487dc8356a892ee027e9b9fc2))
- **tui:** Mount the structured preview without blocking input in [#5808](https://github.com/agent-of-empires/agent-of-empires/pull/5808) by [@athal7](https://github.com/athal7) ([`7b1c014`](https://github.com/agent-of-empires/agent-of-empires/commit/7b1c0145b9ddf76947273233b28e2e9e48e47bb2))
- **web:** Start side panels closed, with daemon-owned defaults in [#5974](https://github.com/agent-of-empires/agent-of-empires/pull/5974) by [@njbrake](https://github.com/njbrake) ([`b33999e`](https://github.com/agent-of-empires/agent-of-empires/commit/b33999ea711920eafe19f1b03edc36356a5b4539))
- **server:** Answer a re-posted queue id the daemon already delivered in [#5738](https://github.com/agent-of-empires/agent-of-empires/pull/5738) by [@Seluj78](https://github.com/Seluj78) ([`2d223e4`](https://github.com/agent-of-empires/agent-of-empires/commit/2d223e4e859117005804da62e988d2c35e0a881d))
- **session:** Name the command-selector remedy after a reload or restart in [#5930](https://github.com/agent-of-empires/agent-of-empires/pull/5930) by [@klubrake](https://github.com/klubrake) ([`3f2b78e`](https://github.com/agent-of-empires/agent-of-empires/commit/3f2b78edc6391573661aa9664a5937dbe8a9db05))
- **plugin:** Journal default-mode publication in [#5989](https://github.com/agent-of-empires/agent-of-empires/pull/5989) by [@jerome-benoit](https://github.com/jerome-benoit) ([`204b9f3`](https://github.com/agent-of-empires/agent-of-empires/commit/204b9f327e219fe7ab091ef8e8f820759c18eb1d))
- **acp:** Anchor fs handlers against symlink-swap races in [#5779](https://github.com/agent-of-empires/agent-of-empires/pull/5779) by [@Seluj78](https://github.com/Seluj78) ([`ae88440`](https://github.com/agent-of-empires/agent-of-empires/commit/ae88440ee34ff8dab5edec9629a97ee1412e5c76))
- **acp:** Keep plan steps written as list item headings in [#5973](https://github.com/agent-of-empires/agent-of-empires/pull/5973) by [@cwrau](https://github.com/cwrau) ([`ad49c6a`](https://github.com/agent-of-empires/agent-of-empires/commit/ad49c6a2cd9c4e93d158d9e08462a398d0d64f23))
- **web:** Order the Snoozed & archived footer newest sunk first in [#6003](https://github.com/agent-of-empires/agent-of-empires/pull/6003) by [@tessl-app[bot]](https://github.com/tessl-app[bot]) ([`7cbd2fc`](https://github.com/agent-of-empires/agent-of-empires/commit/7cbd2fcab264ea8d26395ede68be02025bf4370d))
- **plugin:** Remove proven empty staging after recovery in [#5988](https://github.com/agent-of-empires/agent-of-empires/pull/5988) by [@jerome-benoit](https://github.com/jerome-benoit) ([`d9cd9e9`](https://github.com/agent-of-empires/agent-of-empires/commit/d9cd9e98c151b84c3845d314ec41bfce5336edab))
- **server:** Refuse Agent default model writes while pin is on in [#6012](https://github.com/agent-of-empires/agent-of-empires/pull/6012) by [@klubrake](https://github.com/klubrake) ([`98c3d0b`](https://github.com/agent-of-empires/agent-of-empires/commit/98c3d0bdad9d96e9189c307008af04618112916c))
- **status:** Match whole approval labels, not bare allow/approve in [#5717](https://github.com/agent-of-empires/agent-of-empires/pull/5717) by [@markphilipp](https://github.com/markphilipp) ([`032981c`](https://github.com/agent-of-empires/agent-of-empires/commit/032981c61cbb478fabda90c3a15b75ed63a2b2f8))
- **acp:** Start a stopped Session when the user messages it, and say it was stopped in [#5980](https://github.com/agent-of-empires/agent-of-empires/pull/5980) by [@Seluj78](https://github.com/Seluj78) ([`90e4503`](https://github.com/agent-of-empires/agent-of-empires/commit/90e4503dbea115e15524cb15a7de05e28a7d3afb))
- **process:** Make the systemd scope probe survive a slow or throttled user manager in [#5875](https://github.com/agent-of-empires/agent-of-empires/pull/5875) by [@cwrau](https://github.com/cwrau) ([`da4a77b`](https://github.com/agent-of-empires/agent-of-empires/commit/da4a77b772068b3fd31ae457d43cc3c3a082b4be))
- **web:** Show Trash as an icon with a count badge in [#6006](https://github.com/agent-of-empires/agent-of-empires/pull/6006) by [@njbrake](https://github.com/njbrake) ([`121dc01`](https://github.com/agent-of-empires/agent-of-empires/commit/121dc011aac9da67aa9f828aeb590e0ea8efd832))
- **server:** Keep wrapped URLs clickable across rows in the live terminal in [#6010](https://github.com/agent-of-empires/agent-of-empires/pull/6010) by [@njbrake](https://github.com/njbrake) ([`83eb9f4`](https://github.com/agent-of-empires/agent-of-empires/commit/83eb9f4cf6f470531c5309a88b9cc56aa4bbf927))
- **web:** Stop the mobile joystick repeating after a lost touch end in [#6008](https://github.com/agent-of-empires/agent-of-empires/pull/6008) by [@njbrake](https://github.com/njbrake) ([`f04f757`](https://github.com/agent-of-empires/agent-of-empires/commit/f04f757aea7feb4474309e2796c44c7abeb85d09))
- **status:** Drop bare approve/allow from cursor and hermes rules in [#6046](https://github.com/agent-of-empires/agent-of-empires/pull/6046) by [@cwrau](https://github.com/cwrau) ([`23e7acd`](https://github.com/agent-of-empires/agent-of-empires/commit/23e7acd07168a01038ee1d5460c07763b08c1d9c))
- **web:** Trim live terminal rows to the latest frame, not a stale one in [#6056](https://github.com/agent-of-empires/agent-of-empires/pull/6056) by [@njbrake](https://github.com/njbrake) ([`8529c11`](https://github.com/agent-of-empires/agent-of-empires/commit/8529c11e958b6adec53c7323b0d845cce2a49f2b))


### Features

- **agents:** Smart-rename sessions with vibe -p in [#5848](https://github.com/agent-of-empires/agent-of-empires/pull/5848) by [@mathias-kende](https://github.com/mathias-kende) ([`cc6baeb`](https://github.com/agent-of-empires/agent-of-empires/commit/cc6baeb0012fc64b8396436bd48e8da32291e403))
- **server:** Report sandbox image pull progress and cancel a pull in [#5846](https://github.com/agent-of-empires/agent-of-empires/pull/5846) by [@klubrake](https://github.com/klubrake) ([`125ff9c`](https://github.com/agent-of-empires/agent-of-empires/commit/125ff9c9cc451da329dd2a86603c73385eb7075d))
- **tui:** Make the narrow layout breakpoint configurable in [#5895](https://github.com/agent-of-empires/agent-of-empires/pull/5895) by [@athal7](https://github.com/athal7) ([`45c548f`](https://github.com/agent-of-empires/agent-of-empires/commit/45c548fce63ddf94ec8754386562fe363b1fd9d3))
- **tui:** Tell phones how to install the Web dashboard for notifications in [#5922](https://github.com/agent-of-empires/agent-of-empires/pull/5922) by [@klubrake](https://github.com/klubrake) ([`938e7a0`](https://github.com/agent-of-empires/agent-of-empires/commit/938e7a002fdcca2e0f63644dea15b63f565e0346))
- **tui:** Show the request an approval asks about, and the question behind a picker in [#5816](https://github.com/agent-of-empires/agent-of-empires/pull/5816) by [@athal7](https://github.com/athal7) ([`d5c521c`](https://github.com/agent-of-empires/agent-of-empires/commit/d5c521ce0185e88291a8e1627f949ea6be944cf7))
- **web:** Add setting for initial structured view history in [#5949](https://github.com/agent-of-empires/agent-of-empires/pull/5949) by [@Seluj78](https://github.com/Seluj78) ([`f104927`](https://github.com/agent-of-empires/agent-of-empires/commit/f104927dd77027cdb675ae5515f49c71c93ed540))
- **plugin-api:** Add suggestions contract (api_version 23) in [#5592](https://github.com/agent-of-empires/agent-of-empires/pull/5592) by [@Seluj78](https://github.com/Seluj78) ([`13119a2`](https://github.com/agent-of-empires/agent-of-empires/commit/13119a21f41c8d372b6096ad055729cc4c3be80f))
- **sessions:** Initial_prompt on session create with ready-wait delivery in [#5594](https://github.com/agent-of-empires/agent-of-empires/pull/5594) by [@Seluj78](https://github.com/Seluj78) ([`7243464`](https://github.com/agent-of-empires/agent-of-empires/commit/72434643febe02f2706adc7378a5b02c87e20247))
- **tui:** Let the structured transcript expand a thought in full in [#5819](https://github.com/agent-of-empires/agent-of-empires/pull/5819) by [@athal7](https://github.com/athal7) ([`1e8bb86`](https://github.com/agent-of-empires/agent-of-empires/commit/1e8bb86d0ddf6c81afd879de0704958fec04bc55))
- **web:** Plainer adapter version error, a focused update, and a card for a failed one in [#5958](https://github.com/agent-of-empires/agent-of-empires/pull/5958) by [@klubrake](https://github.com/klubrake) ([`0284153`](https://github.com/agent-of-empires/agent-of-empires/commit/0284153d4d1ad6738387a5e00201a20a2743d378))
- **sessions:** Ignore a managed session and reclaim ownership in [#5841](https://github.com/agent-of-empires/agent-of-empires/pull/5841) by [@athal7](https://github.com/athal7) ([`964f8e3`](https://github.com/agent-of-empires/agent-of-empires/commit/964f8e3612ad554ea47450ac496bd20fefb9b2cf))
- **plugin:** Add the mcp.rewrite hook in [#4799](https://github.com/agent-of-empires/agent-of-empires/pull/4799) by [@cwrau](https://github.com/cwrau) ([`db93f80`](https://github.com/agent-of-empires/agent-of-empires/commit/db93f80886c54461b273bb7c485be34e73dc365c))
- **sandbox:** Default the sandbox image to the tag matching this aoe version in [#5814](https://github.com/agent-of-empires/agent-of-empires/pull/5814) by [@cwrau](https://github.com/cwrau) ([`b493c56`](https://github.com/agent-of-empires/agent-of-empires/commit/b493c56f205b8de5de44d88c4b24e31f176a7237))
- **telemetry:** Report accessory feature usage, with the Daemon as the only consent authority in [#5882](https://github.com/agent-of-empires/agent-of-empires/pull/5882) by [@njbrake](https://github.com/njbrake) ([`e288526`](https://github.com/agent-of-empires/agent-of-empires/commit/e2885264e64414d9569282b6d4459fcecfc8fa50))
- **plugin:** Stamp origin on forwarded plugin actions in [#5953](https://github.com/agent-of-empires/agent-of-empires/pull/5953) by [@Seluj78](https://github.com/Seluj78) ([`383a7c2`](https://github.com/agent-of-empires/agent-of-empires/commit/383a7c2959f4ff0eb70544cc5242283c05eb6451))
- **acp:** Record the submitting surface on UserPromptSent in [#5954](https://github.com/agent-of-empires/agent-of-empires/pull/5954) by [@Seluj78](https://github.com/Seluj78) ([`89cdc7e`](https://github.com/agent-of-empires/agent-of-empires/commit/89cdc7e6b02e6144ff5cf1fb95f472fcc7e1b197))
- **server:** Set one Agent's default model in a profile, refusing a pin in [#5969](https://github.com/agent-of-empires/agent-of-empires/pull/5969) by [@klubrake](https://github.com/klubrake) ([`7a9c07d`](https://github.com/agent-of-empires/agent-of-empires/commit/7a9c07d1dff811546625e8600d2e77151af255d2))
- **acp:** Fork a declared custom agent's structured session through its own adapter in [#5934](https://github.com/agent-of-empires/agent-of-empires/pull/5934) by [@svetoslavd-airia](https://github.com/svetoslavd-airia) ([`357f745`](https://github.com/agent-of-empires/agent-of-empires/commit/357f74515751ad1c66d159986f15a58c2c218d25))
- **web:** Explain worktrees from the New session wizard's Worktree row in [#5923](https://github.com/agent-of-empires/agent-of-empires/pull/5923) by [@klubrake](https://github.com/klubrake) ([`9103469`](https://github.com/agent-of-empires/agent-of-empires/commit/91034694d31e83afef94cbabc2adf96fdb109ad5))
- **web:** Show phones how to get notifications, in a banner and the tour in [#5920](https://github.com/agent-of-empires/agent-of-empires/pull/5920) by [@klubrake](https://github.com/klubrake) ([`ed1b98d`](https://github.com/agent-of-empires/agent-of-empires/commit/ed1b98da24851cc51271ad2e944bc07e503839e6))
- **web:** Drag the sidebar to the compact rail and closed in [#6005](https://github.com/agent-of-empires/agent-of-empires/pull/6005) by [@njbrake](https://github.com/njbrake) ([`c891d17`](https://github.com/agent-of-empires/agent-of-empires/commit/c891d17aca66b506fc30525c61abbf1ff300002a))
- **cli:** Print a readable transcript from aoe acp history in [#5905](https://github.com/agent-of-empires/agent-of-empires/pull/5905) by [@cwrau](https://github.com/cwrau) ([`ffbffda`](https://github.com/agent-of-empires/agent-of-empires/commit/ffbffda1606ad55e003ee173b4f7659217f5e60a))
- **web:** Offer existing groups in the Edit group dialog in [#5982](https://github.com/agent-of-empires/agent-of-empires/pull/5982) by [@Seluj78](https://github.com/Seluj78) ([`157657f`](https://github.com/agent-of-empires/agent-of-empires/commit/157657fbe180ae7a51f1810924d45e46f9945cae))
- **plugin:** Add per-session composer-status slot in [#5950](https://github.com/agent-of-empires/agent-of-empires/pull/5950) by [@Seluj78](https://github.com/Seluj78) ([`0fcd1d4`](https://github.com/agent-of-empires/agent-of-empires/commit/0fcd1d46ea26830264cff28b178990bb5a9e5edc))
- **web:** Make the picked model the Agent's default from the model picker in [#5936](https://github.com/agent-of-empires/agent-of-empires/pull/5936) by [@klubrake](https://github.com/klubrake) ([`cf793fb`](https://github.com/agent-of-empires/agent-of-empires/commit/cf793fb7bcc3aa45995e237d8d66919003e78390))
- **web:** Crisper terminal text and a font dropdown with JetBrains Mono in [#6007](https://github.com/agent-of-empires/agent-of-empires/pull/6007) by [@njbrake](https://github.com/njbrake) ([`a6717a4`](https://github.com/agent-of-empires/agent-of-empires/commit/a6717a44f848b90504ecbe60a19dbd3a0a93b4c2))


### Performance

- **server:** Project once per status tick and cache claude settings in [#5929](https://github.com/agent-of-empires/agent-of-empires/pull/5929) by [@Seluj78](https://github.com/Seluj78) ([`33d69d9`](https://github.com/agent-of-empires/agent-of-empires/commit/33d69d93eeb3b752fe5d8bd8e4f1ce1022342c1c))
- **acp:** Project sidebar status from the control fold in [#5891](https://github.com/agent-of-empires/agent-of-empires/pull/5891) by [@mrfelton](https://github.com/mrfelton) ([`0e687b9`](https://github.com/agent-of-empires/agent-of-empires/commit/0e687b9e67aa700c12974c9c7db40e249381cb2a))
- **tui:** Cache the wrapped structured transcript between frames in [#5821](https://github.com/agent-of-empires/agent-of-empires/pull/5821) by [@athal7](https://github.com/athal7) ([`855bf56`](https://github.com/agent-of-empires/agent-of-empires/commit/855bf5630b15d6198b48239eda050b14378ef1f3))
- **web:** Build diff highlighter workers as ES modules in [#5919](https://github.com/agent-of-empires/agent-of-empires/pull/5919) by [@Seluj78](https://github.com/Seluj78) ([`7c183fd`](https://github.com/agent-of-empires/agent-of-empires/commit/7c183fdd9b696445dfc234715d373efa3d89fe28))
- **cli:** Faster sandbox stop, aoe ps and aoe list in [#5925](https://github.com/agent-of-empires/agent-of-empires/pull/5925) by [@Seluj78](https://github.com/Seluj78) ([`1092d64`](https://github.com/agent-of-empires/agent-of-empires/commit/1092d6489b873611538b090f49202152b0814221))
- **web:** Throttle structured view persistence and cache per-chunk work in [#5928](https://github.com/agent-of-empires/agent-of-empires/pull/5928) by [@Seluj78](https://github.com/Seluj78) ([`a5f7f02`](https://github.com/agent-of-empires/agent-of-empires/commit/a5f7f0272da81a3d6c72d666f9e186ce31280b25))
- **web:** Shrink the initial bundle 43% and adopt native browser APIs in [#5970](https://github.com/agent-of-empires/agent-of-empires/pull/5970) by [@Seluj78](https://github.com/Seluj78) ([`2a4ddde`](https://github.com/agent-of-empires/agent-of-empires/commit/2a4ddde94b143d42b4b07639168337ffc454ea60))
- **tmux:** Capture status panes by the batched pane id in [#5926](https://github.com/agent-of-empires/agent-of-empires/pull/5926) by [@Seluj78](https://github.com/Seluj78) ([`473aa2f`](https://github.com/agent-of-empires/agent-of-empires/commit/473aa2fc204587fbeb3f9c0c75cb3b43dd378984))


### refactor

- Remove session color labels, show_session_colors and repo group aliases in [#6018](https://github.com/agent-of-empires/agent-of-empires/pull/6018) by [@njbrake](https://github.com/njbrake) ([`575a603`](https://github.com/agent-of-empires/agent-of-empires/commit/575a603dd5f21df5a108a043fcac468375ea564a))



## [1.25.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.25.0) - 2026-11-18


### Bug Fixes

- **tmux:** Treat no-current-target as missing pane list on an empty server in [#5701](https://github.com/agent-of-empires/agent-of-empires/pull/5701) by [@Seluj78](https://github.com/Seluj78) ([`cd981ca`](https://github.com/agent-of-empires/agent-of-empires/commit/cd981ca2d45b807ae4ac18cbc51bccdbc04218c6))
- **process:** Stop counting a zombie as a live process group or pid in [#5695](https://github.com/agent-of-empires/agent-of-empires/pull/5695) by [@cwrau](https://github.com/cwrau) ([`581ac77`](https://github.com/agent-of-empires/agent-of-empires/commit/581ac77cc9daea1f4dde46c96f2382b2f9aefe22))
- **web:** Lift text-dim to body-text contrast on every theme in [#5707](https://github.com/agent-of-empires/agent-of-empires/pull/5707) by [@markphilipp](https://github.com/markphilipp) ([`d3ea03e`](https://github.com/agent-of-empires/agent-of-empires/commit/d3ea03e44c9dcbe032f96ede7b2c09a85c1f0f53))
- **session:** Stop flagging an update when an agent symlink is re-created in [#5686](https://github.com/agent-of-empires/agent-of-empires/pull/5686) by [@Seluj78](https://github.com/Seluj78) ([`cd05d20`](https://github.com/agent-of-empires/agent-of-empires/commit/cd05d20e17642087938a835cac8121663dfdc6db))
- **server:** Reject archiving a trashed session in [#5459](https://github.com/agent-of-empires/agent-of-empires/pull/5459) by [@cwrau](https://github.com/cwrau) ([`f4b98cc`](https://github.com/agent-of-empires/agent-of-empires/commit/f4b98cc813227f5a1aed3c2387a50e14aa77e465))
- **acp:** Drain queued prompts while background work runs in [#5585](https://github.com/agent-of-empires/agent-of-empires/pull/5585) by [@mrfelton](https://github.com/mrfelton) ([`1eb5342`](https://github.com/agent-of-empires/agent-of-empires/commit/1eb5342d08069d7acc6c0cf6aa1849cc562a94f2))
- **process:** Wait for a stopped scope to drain before reporting it non-empty in [#5699](https://github.com/agent-of-empires/agent-of-empires/pull/5699) by [@Seluj78](https://github.com/Seluj78) ([`748ba0f`](https://github.com/agent-of-empires/agent-of-empires/commit/748ba0ffa9c4ad2d84da5a81e3e4ed5a9493f775))
- **tui:** Paint a pending redraw instead of waiting for the next event in [#5712](https://github.com/agent-of-empires/agent-of-empires/pull/5712) by [@athal7](https://github.com/athal7) ([`5b68460`](https://github.com/agent-of-empires/agent-of-empires/commit/5b684602ef09a1aaf35b215b2c314ce7168b70c3))
- **tui:** Turn off only this daemon's Funnel port instead of resetting every port in [#5714](https://github.com/agent-of-empires/agent-of-empires/pull/5714) by [@cwrau](https://github.com/cwrau) ([`fb8039e`](https://github.com/agent-of-empires/agent-of-empires/commit/fb8039e22fe81dd2ffa903466cc3fb0628d9434e))
- **acp:** Point the container-missing message at Recreate in [#5716](https://github.com/agent-of-empires/agent-of-empires/pull/5716) by [@klubrake](https://github.com/klubrake) ([`b1e2305`](https://github.com/agent-of-empires/agent-of-empires/commit/b1e2305ec5cf275d1d317ae790bc07e8abadb158))
- **plugin:** Redact update-check errors returned to API clients in [#5700](https://github.com/agent-of-empires/agent-of-empires/pull/5700) by [@Seluj78](https://github.com/Seluj78) ([`e4f036d`](https://github.com/agent-of-empires/agent-of-empires/commit/e4f036defa73fe65d0a3fe80a9f6ad7c708741ea))
- De-flake live drag-ring, triage menu and unowned-stop tests in [#5720](https://github.com/agent-of-empires/agent-of-empires/pull/5720) by [@Seluj78](https://github.com/Seluj78) ([`4febd67`](https://github.com/agent-of-empires/agent-of-empires/commit/4febd677c393c5e418ac77d0310b6264fc39d87a))
- **web:** Keep retained terminals in place when switching in [#5728](https://github.com/agent-of-empires/agent-of-empires/pull/5728) by [@njbrake](https://github.com/njbrake) ([`6a4edad`](https://github.com/agent-of-empires/agent-of-empires/commit/6a4edad047526513fd8a8ccbb6415ee0f6f55795))
- **plugin:** Avoid blocking runtime on asset downloads in [#5732](https://github.com/agent-of-empires/agent-of-empires/pull/5732) by [@jerome-benoit](https://github.com/jerome-benoit) ([`c07429c`](https://github.com/agent-of-empires/agent-of-empires/commit/c07429c3567508f9430f6a7dbb71c83355f31e14))
- **plugin:** Bound manifest reads during staging in [#5731](https://github.com/agent-of-empires/agent-of-empires/pull/5731) by [@jerome-benoit](https://github.com/jerome-benoit) ([`8fc8323`](https://github.com/agent-of-empires/agent-of-empires/commit/8fc83239afa86b6f8bd067700a2a7b4fab163418))
- **process:** Stop process-group cleanup once the group settles in [#5752](https://github.com/agent-of-empires/agent-of-empires/pull/5752) by [@njbrake](https://github.com/njbrake) ([`2e5e36c`](https://github.com/agent-of-empires/agent-of-empires/commit/2e5e36c18033d4a495645798548701b4cd79701a))
- **web:** Offer Recreate container only where the Session allows it in [#5744](https://github.com/agent-of-empires/agent-of-empires/pull/5744) by [@klubrake](https://github.com/klubrake) ([`240d68c`](https://github.com/agent-of-empires/agent-of-empires/commit/240d68c68a3a025545249169c01da65d606ee4de))
- **server:** Load plugin icons under passphrase auth in [#5735](https://github.com/agent-of-empires/agent-of-empires/pull/5735) by [@njbrake](https://github.com/njbrake) ([`1912a31`](https://github.com/agent-of-empires/agent-of-empires/commit/1912a3172c747f2911327c9ba4a8daf8c92911bd))
- **acp:** Migrate outdated account limits table so failover can read it in [#5771](https://github.com/agent-of-empires/agent-of-empires/pull/5771) by [@cwrau](https://github.com/cwrau) ([`4805550`](https://github.com/agent-of-empires/agent-of-empires/commit/480555068fd92ae3a0a8553fd8068148523944c0))
- **tui:** Keep the request when a trust answer after a setup failure is refused in [#5783](https://github.com/agent-of-empires/agent-of-empires/pull/5783) by [@cwrau](https://github.com/cwrau) ([`8a7ffca`](https://github.com/agent-of-empires/agent-of-empires/commit/8a7ffcac54c1c3b63d1512128f372490a4448b04))
- **web:** Keep the Workflow card when a permission start retitles the call in [#5770](https://github.com/agent-of-empires/agent-of-empires/pull/5770) by [@Seluj78](https://github.com/Seluj78) ([`110f494`](https://github.com/agent-of-empires/agent-of-empires/commit/110f4944da72629b858334597991c0adfee960cf))
- **server:** Keep the auth failure coalesce window fixed in [#5778](https://github.com/agent-of-empires/agent-of-empires/pull/5778) by [@Seluj78](https://github.com/Seluj78) ([`5ff9355`](https://github.com/agent-of-empires/agent-of-empires/commit/5ff9355d8107d48ba9f78b42d8c81d59ec34252b))
- **sandbox:** Stop hook installers following links planted in the sandbox store in [#5780](https://github.com/agent-of-empires/agent-of-empires/pull/5780) by [@Seluj78](https://github.com/Seluj78) ([`786b461`](https://github.com/agent-of-empires/agent-of-empires/commit/786b461cfaad98b8ad07698d35d880fe8e530faf))
- **tui:** Settings fields cut by the viewport show only their own rows in [#5782](https://github.com/agent-of-empires/agent-of-empires/pull/5782) by [@klubrake](https://github.com/klubrake) ([`f3fc774`](https://github.com/agent-of-empires/agent-of-empires/commit/f3fc7740d178c29b89326c5245955b1380d7e54b))
- **acp:** Stop a durable stop fence from exhausting the respawn budget in [#5743](https://github.com/agent-of-empires/agent-of-empires/pull/5743) by [@mrfelton](https://github.com/mrfelton) ([`61894f0`](https://github.com/agent-of-empires/agent-of-empires/commit/61894f099101869e81a540e245b7fc8e1b2676b3))
- **send:** Pace the enter from a plugin's declaration in [#5724](https://github.com/agent-of-empires/agent-of-empires/pull/5724) by [@athal7](https://github.com/athal7) ([`558d953`](https://github.com/agent-of-empires/agent-of-empires/commit/558d95353e6d66994dfd3a58b95961810cbfcc93))
- **deps:** Clear cargo-deny advisories RUSTSEC-2026-0544 and -0543 in [#5820](https://github.com/agent-of-empires/agent-of-empires/pull/5820) by [@Seluj78](https://github.com/Seluj78) ([`ad5cc9d`](https://github.com/agent-of-empires/agent-of-empires/commit/ad5cc9d0ea96944c27ba37da1f9ea17ed817562a))
- **web:** Time out a hung plugin ui-state poll request in [#5824](https://github.com/agent-of-empires/agent-of-empires/pull/5824) by [@cwrau](https://github.com/cwrau) ([`12ad23b`](https://github.com/agent-of-empires/agent-of-empires/commit/12ad23bd5116cfd8aa3381d9e8b3586a6e709afd))
- **containers:** Share one sandbox image pull per runtime and image in [#5809](https://github.com/agent-of-empires/agent-of-empires/pull/5809) by [@klubrake](https://github.com/klubrake) ([`03e54be`](https://github.com/agent-of-empires/agent-of-empires/commit/03e54bee79b86f6ba46ae3638d4a3ed98cd9cb31))


### Features

- **web:** Offer to pull the latest Sandbox image before a create in [#5702](https://github.com/agent-of-empires/agent-of-empires/pull/5702) by [@klubrake](https://github.com/klubrake) ([`3d686f9`](https://github.com/agent-of-empires/agent-of-empires/commit/3d686f9161e0fcb839b2f2d157fec021373b8605))
- **tui:** Let narrow terminals show one pane at a time in [#5696](https://github.com/agent-of-empires/agent-of-empires/pull/5696) by [@athal7](https://github.com/athal7) ([`53f35dc`](https://github.com/agent-of-empires/agent-of-empires/commit/53f35dc0d1b3f4952fd27a20e9b0facfac8395a7))
- **web:** Say what AoE recorded on an Error Session, and don't restart it on open in [#5683](https://github.com/agent-of-empires/agent-of-empires/pull/5683) by [@klubrake](https://github.com/klubrake) ([`bb9ba4f`](https://github.com/agent-of-empires/agent-of-empires/commit/bb9ba4f4fa29da1541d57864e17c6d46d98d9af4))
- **mcp:** Authenticate /mcp callers as their own session in [#4814](https://github.com/agent-of-empires/agent-of-empires/pull/4814) by [@cwrau](https://github.com/cwrau) ([`87d2fba`](https://github.com/agent-of-empires/agent-of-empires/commit/87d2fbaa238be2f5f05a7a6965e3a59b1df5d92a))
- **web:** Edit and save existing text files in the files pane in [#4869](https://github.com/agent-of-empires/agent-of-empires/pull/4869) by [@ph33nx](https://github.com/ph33nx) ([`8729a0d`](https://github.com/agent-of-empires/agent-of-empires/commit/8729a0d097dbdf6ddc9211385c855a169e874548))
- **serve:** Put Tailscale Funnel on 8443 or 10000 with --funnel-port in [#5657](https://github.com/agent-of-empires/agent-of-empires/pull/5657) by [@klubrake](https://github.com/klubrake) ([`3039371`](https://github.com/agent-of-empires/agent-of-empires/commit/303937147761c9bb3deddc0790756aafc9634c42))
- **web:** Focus the first editable field when a modal or wizard panel opens in [#5589](https://github.com/agent-of-empires/agent-of-empires/pull/5589) by [@markphilipp](https://github.com/markphilipp) ([`8056925`](https://github.com/agent-of-empires/agent-of-empires/commit/8056925f77619af3462d721c13a29d72ecf66482))
- **plugin-api:** Declare session-id capture for API 22 in [#5706](https://github.com/agent-of-empires/agent-of-empires/pull/5706) by [@athal7](https://github.com/athal7) ([`b67f78a`](https://github.com/agent-of-empires/agent-of-empires/commit/b67f78abf5b6fdf3602d3568d1f1aa22e2cb15f0))
- **plugins:** Pin plugin-freebuf 0.1.1 in featured.toml in [#5675](https://github.com/agent-of-empires/agent-of-empires/pull/5675) by [@athal7](https://github.com/athal7) ([`70390d4`](https://github.com/agent-of-empires/agent-of-empires/commit/70390d478b53c03ab71564f15de16e152bc33295))
- **cli:** Route plugin lifecycle writes through the daemon in [#5453](https://github.com/agent-of-empires/agent-of-empires/pull/5453) by [@jerome-benoit](https://github.com/jerome-benoit) ([`d7b9af6`](https://github.com/agent-of-empires/agent-of-empires/commit/d7b9af67f7e86510779f1310dda8cba1fc72cf4a))
- **sandbox:** Add a separate sandbox login that aoe runs in [#4676](https://github.com/agent-of-empires/agent-of-empires/pull/4676) by [@cwrau](https://github.com/cwrau) ([`4b48713`](https://github.com/agent-of-empires/agent-of-empires/commit/4b48713c9664a9f150a822a8e9b5e574d2831c2d))
- **web:** Show a container-gone banner with Recreate container in [#5715](https://github.com/agent-of-empires/agent-of-empires/pull/5715) by [@klubrake](https://github.com/klubrake) ([`87abaab`](https://github.com/agent-of-empires/agent-of-empires/commit/87abaabc2ba15d8f4a1f3b7691b1516cacbf2c46))
- **server:** Say whether a switch to Terminal view continues the conversation in [#5674](https://github.com/agent-of-empires/agent-of-empires/pull/5674) by [@klubrake](https://github.com/klubrake) ([`49e08c4`](https://github.com/agent-of-empires/agent-of-empires/commit/49e08c4b7a79298dfe02648122bdbe46bdff015e))
- **mcp:** Add send_to_parent and default create_session's parent in [#5736](https://github.com/agent-of-empires/agent-of-empires/pull/5736) by [@njbrake](https://github.com/njbrake) ([`18dc904`](https://github.com/agent-of-empires/agent-of-empires/commit/18dc904091c6e057c54fe1e94d57a5bfcceadee1))
- **mcp:** Add wait_for, list_approvals and approve tools in [#5753](https://github.com/agent-of-empires/agent-of-empires/pull/5753) by [@njbrake](https://github.com/njbrake) ([`345898e`](https://github.com/agent-of-empires/agent-of-empires/commit/345898effc66aa7782ada2c7d510eb30d6320a46))
- **web:** Say what a queued message waits on in the sidebar chip in [#5711](https://github.com/agent-of-empires/agent-of-empires/pull/5711) by [@klubrake](https://github.com/klubrake) ([`315072d`](https://github.com/agent-of-empires/agent-of-empires/commit/315072d351695fa0afc195a899c7323806049779))
- **web:** Switch account in the background with an inline status in [#5741](https://github.com/agent-of-empires/agent-of-empires/pull/5741) by [@cwrau](https://github.com/cwrau) ([`f5c6007`](https://github.com/agent-of-empires/agent-of-empires/commit/f5c60071a4e9a5fe0a914df098b842dae2b6b789))
- **settings:** Add restart and web_only setting flags in [#5764](https://github.com/agent-of-empires/agent-of-empires/pull/5764) by [@klubrake](https://github.com/klubrake) ([`b074f81`](https://github.com/agent-of-empires/agent-of-empires/commit/b074f8165adb395c6749546f5a61adc1dc292770))
- **plugins:** Pin plugin-omp 0.5.0 in the featured index in [#5772](https://github.com/agent-of-empires/agent-of-empires/pull/5772) by [@athal7](https://github.com/athal7) ([`7dcadb9`](https://github.com/agent-of-empires/agent-of-empires/commit/7dcadb91d800c8362ae88e764829b1540f476b0c))
- **acp:** Let a custom agent declare its conversation reset command in [#5432](https://github.com/agent-of-empires/agent-of-empires/pull/5432) by [@mrfelton](https://github.com/mrfelton) ([`74e7c3b`](https://github.com/agent-of-empires/agent-of-empires/commit/74e7c3b4db59479a812cba597bdcc5125da74c69))
- **web:** Settings rows with a plain line, tags, lock and copyable key in [#5812](https://github.com/agent-of-empires/agent-of-empires/pull/5812) by [@klubrake](https://github.com/klubrake) ([`cdd8122`](https://github.com/agent-of-empires/agent-of-empires/commit/cdd81226e6c0fc011c4febe3ddb6986eb68bc98e))
- **plugin:** Pin plugin-opencode and honour unsupported versions in [#5831](https://github.com/agent-of-empires/agent-of-empires/pull/5831) by [@athal7](https://github.com/athal7) ([`c74c009`](https://github.com/agent-of-empires/agent-of-empires/commit/c74c009155e1feae857b2facffe44be803f4ba28))


### Performance

- **acp:** Find event types through the discriminant index in [#5698](https://github.com/agent-of-empires/agent-of-empires/pull/5698) by [@mrfelton](https://github.com/mrfelton) ([`d56c981`](https://github.com/agent-of-empires/agent-of-empires/commit/d56c98129d896fbf17f9c9839b350bdca6f53769))
- **serve:** Keep session config across publishes in [#5739](https://github.com/agent-of-empires/agent-of-empires/pull/5739) by [@Seluj78](https://github.com/Seluj78) ([`a74394c`](https://github.com/agent-of-empires/agent-of-empires/commit/a74394c8541be9160a0a99e3384b738975f87aac))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.24.0...v1.25.0

## [1.24.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.24.0) - 2026-11-15


### Bug Fixes

- **web:** Disable Structured view in the wizard when the ACP adapter is missing in [#5488](https://github.com/agent-of-empires/agent-of-empires/pull/5488) by [@klubrake](https://github.com/klubrake) ([`55952f6`](https://github.com/agent-of-empires/agent-of-empires/commit/55952f6b66f14d45b1508492a1f0fb90f0f94582))
- **session:** Preserve native launch prefixes in [#5535](https://github.com/agent-of-empires/agent-of-empires/pull/5535) by [@athal7](https://github.com/athal7) ([`4fcce90`](https://github.com/agent-of-empires/agent-of-empires/commit/4fcce909490522e5c0b1cf32c612405d327cc335))
- **acp:** Preserve live runners across control channel loss in [#5254](https://github.com/agent-of-empires/agent-of-empires/pull/5254) by [@mrfelton](https://github.com/mrfelton) ([`6bccd48`](https://github.com/agent-of-empires/agent-of-empires/commit/6bccd48f89b4fdea758ad8aa678e3142e8593db3))
- **trash:** Expose safe unfinished-trash retry in [#5472](https://github.com/agent-of-empires/agent-of-empires/pull/5472) by [@jerome-benoit](https://github.com/jerome-benoit) ([`ecbf52e`](https://github.com/agent-of-empires/agent-of-empires/commit/ecbf52ef82ab4854903fa4bad04e01488571aa7d))
- **tui:** Keep Serve work off the event loop in [#5442](https://github.com/agent-of-empires/agent-of-empires/pull/5442) by [@jerome-benoit](https://github.com/jerome-benoit) ([`a4a7d3a`](https://github.com/agent-of-empires/agent-of-empires/commit/a4a7d3aabb8e565c9c6f05455704eb7e0349ddb3))
- **acp:** Keep a session Waiting while a question or approval is pending in [#5617](https://github.com/agent-of-empires/agent-of-empires/pull/5617) by [@Seluj78](https://github.com/Seluj78) ([`d4ab424`](https://github.com/agent-of-empires/agent-of-empires/commit/d4ab424b9a17e789983dddbabf8a882683cd6b9c))
- **ci:** Report Codecov through commit statuses, not check runs in [#5632](https://github.com/agent-of-empires/agent-of-empires/pull/5632) by [@Seluj78](https://github.com/Seluj78) ([`136a6a7`](https://github.com/agent-of-empires/agent-of-empires/commit/136a6a7ec728e1235c4c16293e7f2701ed31cfe8))
- **status:** Read codex's and gemini's first-run trust dialogs as waiting in [#5604](https://github.com/agent-of-empires/agent-of-empires/pull/5604) by [@klubrake](https://github.com/klubrake) ([`61058ce`](https://github.com/agent-of-empires/agent-of-empires/commit/61058ce97b2813c98674d6d575f6d2dd053c9dbe))
- **server:** Keep worktree under a live pane in startup trash reconcile in [#5565](https://github.com/agent-of-empires/agent-of-empires/pull/5565) by [@cwrau](https://github.com/cwrau) ([`59d2ce4`](https://github.com/agent-of-empires/agent-of-empires/commit/59d2ce42c1c691ef423ea9fb0a47d38bf877b3af))
- **web:** Prefill the group when + is clicked on a group header in [#5576](https://github.com/agent-of-empires/agent-of-empires/pull/5576) by [@cwrau](https://github.com/cwrau) ([`87d4cd6`](https://github.com/agent-of-empires/agent-of-empires/commit/87d4cd6e61efc89cb7b37781cb4a86727d243e52))
- **serve:** Don't take over a live Tailscale Funnel, and notice a takeover in [#5629](https://github.com/agent-of-empires/agent-of-empires/pull/5629) by [@klubrake](https://github.com/klubrake) ([`8ca5bfa`](https://github.com/agent-of-empires/agent-of-empires/commit/8ca5bfa5b6e6ab2c114b54266eba136000abca9f))
- **web:** Open a linked notification toast from the keyboard in [#5418](https://github.com/agent-of-empires/agent-of-empires/pull/5418) by [@klubrake](https://github.com/klubrake) ([`a8b7f7c`](https://github.com/agent-of-empires/agent-of-empires/commit/a8b7f7c2d9ce1ad7d33cda61cd5ef0027f09845b))
- **acp:** Keep subagents alive and show their true state in the card and pane in [#5619](https://github.com/agent-of-empires/agent-of-empires/pull/5619) by [@Seluj78](https://github.com/Seluj78) ([`e673041`](https://github.com/agent-of-empires/agent-of-empires/commit/e673041d0d590fc9b5bc128ac08053f6a1868aeb))
- **web:** Keep the best-reading colour when a contrast lift cannot clear every surface in [#5596](https://github.com/agent-of-empires/agent-of-empires/pull/5596) by [@klubrake](https://github.com/klubrake) ([`e58fbc2`](https://github.com/agent-of-empires/agent-of-empires/commit/e58fbc288682f94eb24488bf18e29bb078daf9cc))
- **tui:** One meaning per key in the Web dashboard view in [#5643](https://github.com/agent-of-empires/agent-of-empires/pull/5643) by [@klubrake](https://github.com/klubrake) ([`3fef047`](https://github.com/agent-of-empires/agent-of-empires/commit/3fef047955356b68d6d50d98be7ce6316ef861e1))
- **web:** Keep background create output, refuse Reopen over a wizard in [#5623](https://github.com/agent-of-empires/agent-of-empires/pull/5623) by [@klubrake](https://github.com/klubrake) ([`af42421`](https://github.com/agent-of-empires/agent-of-empires/commit/af424211d4aa61d90b81f8a8c7f03a9192568c5f))
- **serve:** Resolve session config once per repo across linked worktrees in [#5616](https://github.com/agent-of-empires/agent-of-empires/pull/5616) by [@Seluj78](https://github.com/Seluj78) ([`7a8fa6a`](https://github.com/agent-of-empires/agent-of-empires/commit/7a8fa6a354ff28d4841ed4a97adbb8cc554eb836))
- **acp:** Rekey an account the same before and after its config root exists in [#5648](https://github.com/agent-of-empires/agent-of-empires/pull/5648) by [@athal7](https://github.com/athal7) ([`ebe3f08`](https://github.com/agent-of-empires/agent-of-empires/commit/ebe3f08ea7b861b7794cd74e0703bfb752510ccc))
- **serve:** Allow blob: media in the dashboard CSP so sounds play in [#5653](https://github.com/agent-of-empires/agent-of-empires/pull/5653) by [@Seluj78](https://github.com/Seluj78) ([`85846b4`](https://github.com/agent-of-empires/agent-of-empires/commit/85846b4f382570328f14aeea9fb3b749ad02de49))
- **web:** Pin composer transition via pinToBottom so a late top scroll cannot unpin in [#5660](https://github.com/agent-of-empires/agent-of-empires/pull/5660) by [@cwrau](https://github.com/cwrau) ([`c44be02`](https://github.com/agent-of-empires/agent-of-empires/commit/c44be02b9a125a330dc1d2c8cd518ffb3c3104ad))
- **web:** Honor yolo and sandbox defaults when opening the wizard from an empty project row in [#5659](https://github.com/agent-of-empires/agent-of-empires/pull/5659) by [@cwrau](https://github.com/cwrau) ([`5164e25`](https://github.com/agent-of-empires/agent-of-empires/commit/5164e256c6754469bdebadd184625d07a519eb2c))
- **process:** Treat a zombie runner as not live in [#5667](https://github.com/agent-of-empires/agent-of-empires/pull/5667) by [@klubrake](https://github.com/klubrake) ([`d07164e`](https://github.com/agent-of-empires/agent-of-empires/commit/d07164ea70673b9bd6f119c8e78253a2f1303b5a))
- **tui:** Flash deletion cleanup notes instead of a blocking dialog in [#5641](https://github.com/agent-of-empires/agent-of-empires/pull/5641) by [@athal7](https://github.com/athal7) ([`5b6d208`](https://github.com/agent-of-empires/agent-of-empires/commit/5b6d208f3e89a542f8e33d5ed8009e91da4e0ecc))
- Preserve contrast of archived and snoozed session labels in [#5658](https://github.com/agent-of-empires/agent-of-empires/pull/5658) by [@mvanhorn](https://github.com/mvanhorn) ([`1cd6aeb`](https://github.com/agent-of-empires/agent-of-empires/commit/1cd6aebf24c9fe80bd8b90cce62921da9acd3c35))
- **acp:** Keep owner stop that lands before failover locks in [#5684](https://github.com/agent-of-empires/agent-of-empires/pull/5684) by [@cwrau](https://github.com/cwrau) ([`f212057`](https://github.com/agent-of-empires/agent-of-empires/commit/f212057f3fb60be2f1deb4b36155162c4442cdc4))
- **serve:** Read only [serve] when resolving the default port in [#5685](https://github.com/agent-of-empires/agent-of-empires/pull/5685) by [@Seluj78](https://github.com/Seluj78) ([`3e11b90`](https://github.com/agent-of-empires/agent-of-empires/commit/3e11b9084dd5b1d4cb67a7848cd4b38da5b49c7a))
- **serve:** Resolve resume config once per profile per projection in [#5669](https://github.com/agent-of-empires/agent-of-empires/pull/5669) by [@Seluj78](https://github.com/Seluj78) ([`64a5d3b`](https://github.com/agent-of-empires/agent-of-empires/commit/64a5d3b83a0e919644a4431b60b1e042ede727d8))
- **cli:** Reject overrides for plugin agent selection in [#5546](https://github.com/agent-of-empires/agent-of-empires/pull/5546) by [@athal7](https://github.com/athal7) ([`fbde31c`](https://github.com/agent-of-empires/agent-of-empires/commit/fbde31c105937f113071ad06760f25b015fe80a8))
- **status:** Resolve provider status through the detection alias by [@athal7](https://github.com/athal7) ([`57518d8`](https://github.com/agent-of-empires/agent-of-empires/commit/57518d82c87df3cf070ac5e8daddb0efe9be39b9))
- **plugin:** Keep configured custom agents out of plugin ownership in [#5560](https://github.com/agent-of-empires/agent-of-empires/pull/5560) by [@athal7](https://github.com/athal7) ([`69aa283`](https://github.com/agent-of-empires/agent-of-empires/commit/69aa28334e5dde8816211b356dc0b937fd0129a4))


### Features

- **session:** Start new sessions as a single-repo workspace in [#5391](https://github.com/agent-of-empires/agent-of-empires/pull/5391) by [@markphilipp](https://github.com/markphilipp) ([`c5a1688`](https://github.com/agent-of-empires/agent-of-empires/commit/c5a1688f84da1d673d2c19afece1d317eed0d355))
- **web:** Dock one "another window has control" strip in the live terminal in [#5551](https://github.com/agent-of-empires/agent-of-empires/pull/5551) by [@klubrake](https://github.com/klubrake) ([`ac13fb5`](https://github.com/agent-of-empires/agent-of-empires/commit/ac13fb5de5add0a5c37529e3d9bfdbdd9415c109))
- **web:** One Input/Activity/Output view for every sub-agent in [#5396](https://github.com/agent-of-empires/agent-of-empires/pull/5396) by [@Seluj78](https://github.com/Seluj78) ([`73ec668`](https://github.com/agent-of-empires/agent-of-empires/commit/73ec66856f478d7809263e24b49bf111722e83a8))
- **mcp:** Create, drive and read sessions over /mcp in [#5462](https://github.com/agent-of-empires/agent-of-empires/pull/5462) by [@klubrake](https://github.com/klubrake) ([`4ebedd5`](https://github.com/agent-of-empires/agent-of-empires/commit/4ebedd5738fa04639251f8cfa38badbda41fbead))
- **server:** Add skip_on_create to create a session without setup in [#5605](https://github.com/agent-of-empires/agent-of-empires/pull/5605) by [@klubrake](https://github.com/klubrake) ([`09310df`](https://github.com/agent-of-empires/agent-of-empires/commit/09310dfcd433d6f12b258e72c9c943aade774805))
- **acp:** Fail over to another Claude account when a session parks on a rate limit in [#5451](https://github.com/agent-of-empires/agent-of-empires/pull/5451) by [@cwrau](https://github.com/cwrau) ([`77d2701`](https://github.com/agent-of-empires/agent-of-empires/commit/77d270198950b33a09dc5870fb9b4e1bf00b451f))
- **daemon:** Name the live terminal's holder, re-arm the grid on claim in [#5568](https://github.com/agent-of-empires/agent-of-empires/pull/5568) by [@klubrake](https://github.com/klubrake) ([`68babbc`](https://github.com/agent-of-empires/agent-of-empires/commit/68babbc2f81f72a6cf620185379a05205add31d4))
- **serve:** Configure the daemon port and clear a stale serve record in [#5591](https://github.com/agent-of-empires/agent-of-empires/pull/5591) by [@Seluj78](https://github.com/Seluj78) ([`7ad6f46`](https://github.com/agent-of-empires/agent-of-empires/commit/7ad6f46da3d97d47bfbda743f202908d0f6c64bf))
- **cli:** Add aoe add --skip-on-create in [#5645](https://github.com/agent-of-empires/agent-of-empires/pull/5645) by [@klubrake](https://github.com/klubrake) ([`bf803e3`](https://github.com/agent-of-empires/agent-of-empires/commit/bf803e36b7853227a191f43077d73c3aae71641e))
- **web:** Guided /setup wizard with progress from real config and a setup banner in [#5399](https://github.com/agent-of-empires/agent-of-empires/pull/5399) by [@Seluj78](https://github.com/Seluj78) ([`3c5d95f`](https://github.com/agent-of-empires/agent-of-empires/commit/3c5d95f6cbfce9c89bf04ae0e924e3146335ff0d))
- **tui:** Show a footer line, not a dialog, on a live takeover in [#5644](https://github.com/agent-of-empires/agent-of-empires/pull/5644) by [@klubrake](https://github.com/klubrake) ([`eaa0d3d`](https://github.com/agent-of-empires/agent-of-empires/commit/eaa0d3ddab3e03b12e4eecef9140f5bb714a0b77))
- **web:** Offer Create without setup after a failed on_create hook in [#5649](https://github.com/agent-of-empires/agent-of-empires/pull/5649) by [@klubrake](https://github.com/klubrake) ([`d134cfd`](https://github.com/agent-of-empires/agent-of-empires/commit/d134cfd8bcba25c06c2006c3c4abc7da368a4621))
- **serve:** Show in Remote Access why the Funnel link is withdrawn in [#5647](https://github.com/agent-of-empires/agent-of-empires/pull/5647) by [@klubrake](https://github.com/klubrake) ([`b71f312`](https://github.com/agent-of-empires/agent-of-empires/commit/b71f3123148dfcdbc958aaefdbc49063d8529a0c))
- **web:** Show Retry's progress as the startup line, and a plain empty state while the Agent isn't running in [#5672](https://github.com/agent-of-empires/agent-of-empires/pull/5672) by [@klubrake](https://github.com/klubrake) ([`b754eaf`](https://github.com/agent-of-empires/agent-of-empires/commit/b754eaf086ef4a10a1b54cad48b0b3b42bc2f690))
- **acp:** Report a sandbox container removed mid-run as a typed startup cause in [#5666](https://github.com/agent-of-empires/agent-of-empires/pull/5666) by [@klubrake](https://github.com/klubrake) ([`3d9a74c`](https://github.com/agent-of-empires/agent-of-empires/commit/3d9a74c92b4f40d9a1b801a35a52176ff7561cce))
- **web:** Offer Recreate container on the startup error screen in [#5655](https://github.com/agent-of-empires/agent-of-empires/pull/5655) by [@klubrake](https://github.com/klubrake) ([`1fa5e5e`](https://github.com/agent-of-empires/agent-of-empires/commit/1fa5e5e6a394809151cdf9c9b4e4c3bf0edac42e))
- **plugins:** Pin plugin-linear 0.1.0 in featured.toml in [#5664](https://github.com/agent-of-empires/agent-of-empires/pull/5664) by [@athal7](https://github.com/athal7) ([`f87a415`](https://github.com/agent-of-empires/agent-of-empires/commit/f87a4153bb92db4bfe580ec6f3d2a56b98f37fba))
- **web:** Switch Claude accounts from the usage-limit banner and sidebar menu in [#5450](https://github.com/agent-of-empires/agent-of-empires/pull/5450) by [@cwrau](https://github.com/cwrau) ([`439e6d0`](https://github.com/agent-of-empires/agent-of-empires/commit/439e6d0c0b297ddc1abc4ed25acef0272fe2e0eb))
- **web:** Lead the wizard's Sandbox row with the image's update status in [#5626](https://github.com/agent-of-empires/agent-of-empires/pull/5626) by [@klubrake](https://github.com/klubrake) ([`ddc1574`](https://github.com/agent-of-empires/agent-of-empires/commit/ddc1574b3a447b42cbfac44bdb798e9f55620b1a))
- **tui:** Add a setting to hide the structured badge in [#5607](https://github.com/agent-of-empires/agent-of-empires/pull/5607) by [@athal7](https://github.com/athal7) ([`caeb8c8`](https://github.com/agent-of-empires/agent-of-empires/commit/caeb8c8f0de221482aa7b4065edd383fc8130f96))
- **tui:** Offer Retry or Create without setup when on_create fails in [#5656](https://github.com/agent-of-empires/agent-of-empires/pull/5656) by [@klubrake](https://github.com/klubrake) ([`3fcd5ea`](https://github.com/agent-of-empires/agent-of-empires/commit/3fcd5ea4b2f37179a3ea9b023d7275caa4f1d983))
- **server:** Pull the latest sandbox image as part of create in [#5628](https://github.com/agent-of-empires/agent-of-empires/pull/5628) by [@klubrake](https://github.com/klubrake) ([`0dedf44`](https://github.com/agent-of-empires/agent-of-empires/commit/0dedf44ef134895c9d035f17cac29f9e8cd01d41))
- **plugin:** Consume agent declarations in host in [#5538](https://github.com/agent-of-empires/agent-of-empires/pull/5538) by [@athal7](https://github.com/athal7) ([`14e276e`](https://github.com/agent-of-empires/agent-of-empires/commit/14e276e96ffe22f96932e67efe1be16d30570675))
- **plugin:** Cut over OMP declarations with fallback in [#5541](https://github.com/agent-of-empires/agent-of-empires/pull/5541) by [@athal7](https://github.com/athal7) ([`564a184`](https://github.com/agent-of-empires/agent-of-empires/commit/564a184ffbdaca99548097cc560dbc51d4c5f840))
- **server:** Say how many messages each queue holds and what it waits on in [#5697](https://github.com/agent-of-empires/agent-of-empires/pull/5697) by [@klubrake](https://github.com/klubrake) ([`b7b8174`](https://github.com/agent-of-empires/agent-of-empires/commit/b7b8174dc570e2c4a856cde7b1fcb7a1daa63919))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.23.0...v1.24.0

## [1.23.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.23.0) - 2026-11-11


### Bug Fixes

- **tui:** Lock Yolo in the new-session dialog for the agent each view runs in [#5412](https://github.com/agent-of-empires/agent-of-empires/pull/5412) by [@klubrake](https://github.com/klubrake) ([`ec5be5a`](https://github.com/agent-of-empires/agent-of-empires/commit/ec5be5a6aa01de21f90d2d345367577451e1a29b))
- **web:** Keep the sidebar selection when Escape closes a popup in [#5417](https://github.com/agent-of-empires/agent-of-empires/pull/5417) by [@klubrake](https://github.com/klubrake) ([`04a97b4`](https://github.com/agent-of-empires/agent-of-empires/commit/04a97b42faea445535535e35da0e15ee863a2b8b))
- **web:** Keep retained structured views in place when switching in [#5491](https://github.com/agent-of-empires/agent-of-empires/pull/5491) by [@njbrake](https://github.com/njbrake) ([`b348fee`](https://github.com/agent-of-empires/agent-of-empires/commit/b348feeb1ab4def35d7611eb61222eb8bb1cf03b))
- **cli:** Stop the structured runner when a session is archived in [#4454](https://github.com/agent-of-empires/agent-of-empires/pull/4454) by [@cwrau](https://github.com/cwrau) ([`626dcfb`](https://github.com/agent-of-empires/agent-of-empires/commit/626dcfbf13e43377c5c7e81ed4fd116a81d21104))
- **status:** Let parked Vibe sessions report idle in [#5492](https://github.com/agent-of-empires/agent-of-empires/pull/5492) by [@njbrake](https://github.com/njbrake) ([`137ab8a`](https://github.com/agent-of-empires/agent-of-empires/commit/137ab8af36e30a91307977e35319925842912897))
- **deps:** Bump rusqlite to 0.41 for bundled SQLite 3.54 (RUSTSEC-2026-0459) in [#5506](https://github.com/agent-of-empires/agent-of-empires/pull/5506) by [@Seluj78](https://github.com/Seluj78) ([`c7494f7`](https://github.com/agent-of-empires/agent-of-empires/commit/c7494f74e7af45b6c0e8e54bb798d907f4efaa50))
- **acp:** Rearm explicitly started structured workers in [#5379](https://github.com/agent-of-empires/agent-of-empires/pull/5379) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3b3b433`](https://github.com/agent-of-empires/agent-of-empires/commit/3b3b433850f037aafb20cd635e97ef0e9846e7c9))
- **web:** Make ACP approval buttons usable offline, by keyboard, and after a failed submit in [#5501](https://github.com/agent-of-empires/agent-of-empires/pull/5501) by [@njbrake](https://github.com/njbrake) ([`da5052d`](https://github.com/agent-of-empires/agent-of-empires/commit/da5052d3ecac29d7399ea59def0d47fa6ed66419))
- **tui:** Preserve graphemes across ANSI style changes in [#5463](https://github.com/agent-of-empires/agent-of-empires/pull/5463) by [@jerome-benoit](https://github.com/jerome-benoit) ([`6570dd6`](https://github.com/agent-of-empires/agent-of-empires/commit/6570dd67ee48a2daba9b6257174e96ef9e2254f2))
- **acp:** Save worker events off the drain path and read on separate connections in [#5252](https://github.com/agent-of-empires/agent-of-empires/pull/5252) by [@mrfelton](https://github.com/mrfelton) ([`7c902f3`](https://github.com/agent-of-empires/agent-of-empires/commit/7c902f362fd99582bbd96c3916a2d97647990961))
- **web:** Preserve transcript bottom pin on mobile resize in [#5497](https://github.com/agent-of-empires/agent-of-empires/pull/5497) by [@jerome-benoit](https://github.com/jerome-benoit) ([`055fc40`](https://github.com/agent-of-empires/agent-of-empires/commit/055fc40185d61b836949c40d70d830395f0f4817))
- **acp:** Keep sessions working across an aoe restart in [#5452](https://github.com/agent-of-empires/agent-of-empires/pull/5452) by [@cwrau](https://github.com/cwrau) ([`bcce5da`](https://github.com/agent-of-empires/agent-of-empires/commit/bcce5dae8b59f53ca43f4dd586dd3177962babe0))
- **web:** Center the update banner and tighten the banners' text in [#5523](https://github.com/agent-of-empires/agent-of-empires/pull/5523) by [@klubrake](https://github.com/klubrake) ([`53e89b0`](https://github.com/agent-of-empires/agent-of-empires/commit/53e89b02a2cc34f4f7be02077b7b2d0ce4b1e59d))
- **server:** Count repo hooks in /api/agents create readiness in [#5507](https://github.com/agent-of-empires/agent-of-empires/pull/5507) by [@klubrake](https://github.com/klubrake) ([`719b874`](https://github.com/agent-of-empires/agent-of-empires/commit/719b874262777181d8a783a0ed957455786b99e5))
- **acp:** Refresh retained history by content identity in [#5464](https://github.com/agent-of-empires/agent-of-empires/pull/5464) by [@jerome-benoit](https://github.com/jerome-benoit) ([`73f04ca`](https://github.com/agent-of-empires/agent-of-empires/commit/73f04ca90d89a0d72db354ef33d147359773c0d0))
- **tui:** Offer an in-place restart for an outdated local daemon in [#5500](https://github.com/agent-of-empires/agent-of-empires/pull/5500) by [@njbrake](https://github.com/njbrake) ([`6dddd1f`](https://github.com/agent-of-empires/agent-of-empires/commit/6dddd1f7c7d95fc54c74643487c59c8964777ddd))
- **tmux:** Keep environment values off the command line in [#5503](https://github.com/agent-of-empires/agent-of-empires/pull/5503) by [@njbrake](https://github.com/njbrake) ([`517f13b`](https://github.com/agent-of-empires/agent-of-empires/commit/517f13b2eb6ad362d7e8ac0b99f1dbe98a11b09f))
- **server:** Make acp max_concurrent_workers daemon-wide in [#5509](https://github.com/agent-of-empires/agent-of-empires/pull/5509) by [@njbrake](https://github.com/njbrake) ([`1a2f5f4`](https://github.com/agent-of-empires/agent-of-empires/commit/1a2f5f4fa8d0403faa6932bd3f681e6b86573a72))
- **web:** Pause a toast's timeout while it is hovered or focused in [#5530](https://github.com/agent-of-empires/agent-of-empires/pull/5530) by [@ayanpandey](https://github.com/ayanpandey) ([`57aedf7`](https://github.com/agent-of-empires/agent-of-empires/commit/57aedf7f434069dacce2b2bb999643c0061ea2c3))
- **tui:** Keep Tailscale probe timeouts distinct in the provider picker in [#5430](https://github.com/agent-of-empires/agent-of-empires/pull/5430) by [@Seluj78](https://github.com/Seluj78) ([`29879c9`](https://github.com/agent-of-empires/agent-of-empires/commit/29879c9509a793085101cbd84e81749ae1d07013))
- **web:** Retry paired terminal ensure while a launch holds the session in [#5266](https://github.com/agent-of-empires/agent-of-empires/pull/5266) by [@Seluj78](https://github.com/Seluj78) ([`e40e39a`](https://github.com/agent-of-empires/agent-of-empires/commit/e40e39ae8307f170905cdf63e50eed6cb75584d3))
- **web:** Settle queued prompts whose POST response never lands in [#5404](https://github.com/agent-of-empires/agent-of-empires/pull/5404) by [@Seluj78](https://github.com/Seluj78) ([`e190da5`](https://github.com/agent-of-empires/agent-of-empires/commit/e190da5c0e79af4c66e92affa7f12041dbc7be36))
- **update:** Detect a Homebrew Cellar binary without running brew in [#5534](https://github.com/agent-of-empires/agent-of-empires/pull/5534) by [@klubrake](https://github.com/klubrake) ([`a402aa6`](https://github.com/agent-of-empires/agent-of-empires/commit/a402aa638da15bc44c5a030354129a277d312805))
- **acp:** Raise the claude-agent-acp floor to 0.103.0 in [#5554](https://github.com/agent-of-empires/agent-of-empires/pull/5554) by [@Seluj78](https://github.com/Seluj78) ([`e3514d4`](https://github.com/agent-of-empires/agent-of-empires/commit/e3514d4b2c3b5f834e89864478b2a70d01f0484b))
- **acp:** Export the wrapper's agent_config_dir when the session pins the claude-code agent in [#5495](https://github.com/agent-of-empires/agent-of-empires/pull/5495) by [@cwrau](https://github.com/cwrau) ([`e1e80ca`](https://github.com/agent-of-empires/agent-of-empires/commit/e1e80cac9daf9997fc5c0b222e7dd9cc2e7429ad))
- **server:** Move worktree back when a trash relocation is superseded in [#5577](https://github.com/agent-of-empires/agent-of-empires/pull/5577) by [@Seluj78](https://github.com/Seluj78) ([`387d416`](https://github.com/agent-of-empires/agent-of-empires/commit/387d41652b68c0dbb1949e6d5644da7ad7315278))
- **web:** Lift secondary and muted text to body-text contrast in every theme in [#5586](https://github.com/agent-of-empires/agent-of-empires/pull/5586) by [@klubrake](https://github.com/klubrake) ([`2e1b4f2`](https://github.com/agent-of-empires/agent-of-empires/commit/2e1b4f220fd8f79b595fef3c3332503e3b2f313e))
- **web:** Ignore a 401 for a token replaced mid-request in [#5581](https://github.com/agent-of-empires/agent-of-empires/pull/5581) by [@klubrake](https://github.com/klubrake) ([`b89b877`](https://github.com/agent-of-empires/agent-of-empires/commit/b89b877d10d6d98d73c3e4d984e16e010157bc23))
- **cli:** Uninstall each Homebrew aoe with its own brew in [#5582](https://github.com/agent-of-empires/agent-of-empires/pull/5582) by [@klubrake](https://github.com/klubrake) ([`039d41a`](https://github.com/agent-of-empires/agent-of-empires/commit/039d41ad9f315d006e854600a8b3b992fa511356))


### Features

- **sidebar:** Group sessions by status in the TUI and web sidebar in [#5232](https://github.com/agent-of-empires/agent-of-empires/pull/5232) by [@athal7](https://github.com/athal7) ([`ff0a5e3`](https://github.com/agent-of-empires/agent-of-empires/commit/ff0a5e3602b4d054f5b0bc80678e816fb99b432d))
- **settings:** Add setting summaries and task-based labels in [#5390](https://github.com/agent-of-empires/agent-of-empires/pull/5390) by [@klubrake](https://github.com/klubrake) ([`ec91c5e`](https://github.com/agent-of-empires/agent-of-empires/commit/ec91c5e718661ee5f9412aa29b6f54b55c24be38))
- **daemon:** Report the Daemon's aoe version in RuntimeInfo in [#5524](https://github.com/agent-of-empires/agent-of-empires/pull/5524) by [@klubrake](https://github.com/klubrake) ([`5afacba`](https://github.com/agent-of-empires/agent-of-empires/commit/5afacba8422047b7ae1002d0a595402c0ec0006b))
- **plugin:** Validate staged agent declarations in [#5529](https://github.com/agent-of-empires/agent-of-empires/pull/5529) by [@athal7](https://github.com/athal7) ([`7230487`](https://github.com/agent-of-empires/agent-of-empires/commit/72304873c7f4c7470c102509a07a1346b0b2c805))
- **release:** Switch to release-plz and add a nightly channel in [#5481](https://github.com/agent-of-empires/agent-of-empires/pull/5481) by [@Seluj78](https://github.com/Seluj78) ([`4da8144`](https://github.com/agent-of-empires/agent-of-empires/commit/4da81445b9dbf41198e1b3a067e9a0e0b96a4fb9))
- **web:** Dedicated card for Claude SendMessage tool in [#5389](https://github.com/agent-of-empires/agent-of-empires/pull/5389) by [@Seluj78](https://github.com/Seluj78) ([`dbb8454`](https://github.com/agent-of-empires/agent-of-empires/commit/dbb845491021474bc964bd3ae8038be7bf51c3cc))
- **acp:** Show slash command hints and record Remote Control user messages in [#5555](https://github.com/agent-of-empires/agent-of-empires/pull/5555) by [@Seluj78](https://github.com/Seluj78) ([`835a327`](https://github.com/agent-of-empires/agent-of-empires/commit/835a3273cf5b260c5278be1a1e7d1abf44d8b79d))
- **acp:** Toggle Fast mode and Ultracode in the structured view, persist across respawn in [#5557](https://github.com/agent-of-empires/agent-of-empires/pull/5557) by [@Seluj78](https://github.com/Seluj78) ([`0c8c0d1`](https://github.com/agent-of-empires/agent-of-empires/commit/0c8c0d14fc62216d4d218c10794017ec8aaeccfa))
- **web:** Show Claude background shells with command and output in [#5397](https://github.com/agent-of-empires/agent-of-empires/pull/5397) by [@Seluj78](https://github.com/Seluj78) ([`f301835`](https://github.com/agent-of-empires/agent-of-empires/commit/f30183580f9d1c46d03029f2de037ff739b43706))
- **acp:** Adopt the ACP subagents RFD for Claude subagent sessions in [#5553](https://github.com/agent-of-empires/agent-of-empires/pull/5553) by [@Seluj78](https://github.com/Seluj78) ([`5ad544f`](https://github.com/agent-of-empires/agent-of-empires/commit/5ad544f9ca5a6972dea6bf9f9ef7ef4315cad27e))
- **acp:** _meta.aoe primitive contract v1 (hello, leases, idempotency, tool-call annotations) in [#5365](https://github.com/agent-of-empires/agent-of-empires/pull/5365) by [@Seluj78](https://github.com/Seluj78) ([`08a743b`](https://github.com/agent-of-empires/agent-of-empires/commit/08a743b86f445e2573d0b84dbd6d94f06b435610))


### Performance

- Avoid rereading unchanged session files during status polling in [#5256](https://github.com/agent-of-empires/agent-of-empires/pull/5256) by [@mrfelton](https://github.com/mrfelton) ([`865ff80`](https://github.com/agent-of-empires/agent-of-empires/commit/865ff80bb83ff99d5657e66e00924ff19a478c1a))


### New Contributors

- [@ayanpandey](https://github.com/ayanpandey) made their first contribution in [#5530](https://github.com/agent-of-empires/agent-of-empires/pull/5530)


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.22.3...v1.23.0

## [1.22.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.22.3) - 2026-11-08



### Bug Fixes

- **web:** Add retry and dismiss to the pipe contention notice in [#5448](https://github.com/agent-of-empires/agent-of-empires/pull/5448) by [@njbrake](https://github.com/njbrake) ([`919c802`](https://github.com/agent-of-empires/agent-of-empires/commit/919c802936604214b99747908dc0fc797eb17577))
- **acp:** Release the local prompt waiter when the cost-orphan grace ends a turn in [#5474](https://github.com/agent-of-empires/agent-of-empires/pull/5474) by [@cwrau](https://github.com/cwrau) ([`7eb478e`](https://github.com/agent-of-empires/agent-of-empires/commit/7eb478ecdf19c82a452b926a887a16308db3d589))
- **acp:** Keep a queued continuation when the prompt is refused before publish in [#5434](https://github.com/agent-of-empires/agent-of-empires/pull/5434) by [@Seluj78](https://github.com/Seluj78) ([`f114d47`](https://github.com/agent-of-empires/agent-of-empires/commit/f114d471c27d54cad0b96da4aa04116bea7a4e0f))
- **session:** Resume verified Codex rollouts without attested policy in [#5446](https://github.com/agent-of-empires/agent-of-empires/pull/5446) by [@njbrake](https://github.com/njbrake) ([`0863574`](https://github.com/agent-of-empires/agent-of-empires/commit/08635740048b3a086913ce99fc23324d56774242))
- **session:** Resume sandboxed Codex sessions from a verified private store in [#5484](https://github.com/agent-of-empires/agent-of-empires/pull/5484) by [@njbrake](https://github.com/njbrake) ([`7d51451`](https://github.com/agent-of-empires/agent-of-empires/commit/7d514512c8ddfb3116f30eaaadd934c94ba32545))


### Features

- **tui:** Configure paired terminal split sizing in [#5381](https://github.com/agent-of-empires/agent-of-empires/pull/5381) by [@athal7](https://github.com/athal7) ([`278c115`](https://github.com/agent-of-empires/agent-of-empires/commit/278c11580627a6e0bab21509a7289f380f99c857))
- **session:** Switch Claude accounts with restart --tool and acp switch-account in [#5449](https://github.com/agent-of-empires/agent-of-empires/pull/5449) by [@cwrau](https://github.com/cwrau) ([`428570e`](https://github.com/agent-of-empires/agent-of-empires/commit/428570ebb7bcf54de8bcb8bd7ccf2cf2414ad21c))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.22.2...v1.22.3
## [1.22.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.22.2) - 2026-11-08



### Bug Fixes

- **session:** Accept --thinking for managed pi conversations in [#5435](https://github.com/agent-of-empires/agent-of-empires/pull/5435) by [@Seluj78](https://github.com/Seluj78) ([`89ce02e`](https://github.com/agent-of-empires/agent-of-empires/commit/89ce02e7822d6a0fe2023e644e53d3997a6eaa0c))
- **web:** Release stale terminal focus after an iOS app switch in [#5445](https://github.com/agent-of-empires/agent-of-empires/pull/5445) by [@njbrake](https://github.com/njbrake) ([`6d35cd7`](https://github.com/agent-of-empires/agent-of-empires/commit/6d35cd744f4e8e82859dcf9ad4f888918122dc3f))
- **acp:** Close replayed tool calls that arrive with a final status in [#5431](https://github.com/agent-of-empires/agent-of-empires/pull/5431) by [@Seluj78](https://github.com/Seluj78) ([`a090197`](https://github.com/agent-of-empires/agent-of-empires/commit/a0901976e9e88f87fdba49c80de18d2d2d0ef0cd))
- **server:** Log the full create-failure chain and record unawaited panics in [#5438](https://github.com/agent-of-empires/agent-of-empires/pull/5438) by [@Seluj78](https://github.com/Seluj78) ([`8d526b7`](https://github.com/agent-of-empires/agent-of-empires/commit/8d526b7c73e364c057ab0f4c3dc838c18cc926fe))
- **serve:** Release spawn guards before post-launch creation rollback in [#5433](https://github.com/agent-of-empires/agent-of-empires/pull/5433) by [@Seluj78](https://github.com/Seluj78) ([`5600c20`](https://github.com/agent-of-empires/agent-of-empires/commit/5600c2028cbf9a9f210e95d13c744a4ba23790f6))
- **test:** Root integration temp home in /tmp so Daemon socket fits on macOS in [#5437](https://github.com/agent-of-empires/agent-of-empires/pull/5437) by [@Seluj78](https://github.com/Seluj78) ([`1974d5a`](https://github.com/agent-of-empires/agent-of-empires/commit/1974d5ac35c956188a2de7433f3f47e9b6b27bec))
- **hooks:** Drop Claude status events from another conversation in [#5439](https://github.com/agent-of-empires/agent-of-empires/pull/5439) by [@Seluj78](https://github.com/Seluj78) ([`3d70848`](https://github.com/agent-of-empires/agent-of-empires/commit/3d70848feb8944a9d0384f4fa5818dcaa5caa766))
- **acp:** Broadcast each session's events in seq order in [#5416](https://github.com/agent-of-empires/agent-of-empires/pull/5416) by [@klubrake](https://github.com/klubrake) ([`460ac94`](https://github.com/agent-of-empires/agent-of-empires/commit/460ac94b5c7b76392e99bec0d3860f24ee704b0d))
- **web:** List every registered Project when grouping By group in [#5420](https://github.com/agent-of-empires/agent-of-empires/pull/5420) by [@klubrake](https://github.com/klubrake) ([`49b1f25`](https://github.com/agent-of-empires/agent-of-empires/commit/49b1f259cbe8564041ca4db88471e8c9dfbe0598))
- **process:** Cap polling at SIGTERM boundary in [#5457](https://github.com/agent-of-empires/agent-of-empires/pull/5457) by [@jerome-benoit](https://github.com/jerome-benoit) ([`d22ddf8`](https://github.com/agent-of-empires/agent-of-empires/commit/d22ddf81eefa3d9e656c68f82c2fc1c0acab92be))
- **daemon:** Honor configured services during autostart in [#5283](https://github.com/agent-of-empires/agent-of-empires/pull/5283) by [@jerome-benoit](https://github.com/jerome-benoit) ([`0d105f7`](https://github.com/agent-of-empires/agent-of-empires/commit/0d105f7a6bee8c97464caf943bf64081ea725991))
- **tui:** Share and align plugin status badges in [#5349](https://github.com/agent-of-empires/agent-of-empires/pull/5349) by [@athal7](https://github.com/athal7) ([`b6ac206`](https://github.com/agent-of-empires/agent-of-empires/commit/b6ac206de2dae8d9aacd5373f22fefaedcee6d8d))
- **tui:** Inspect trash transcripts read-only in [#5143](https://github.com/agent-of-empires/agent-of-empires/pull/5143) by [@jerome-benoit](https://github.com/jerome-benoit) ([`75b33e9`](https://github.com/agent-of-empires/agent-of-empires/commit/75b33e90347e3736a2440da1ae24ed87e43f02f4))
- **core:** Keep idle auto-stop from killing a newly admitted prompt in [#5473](https://github.com/agent-of-empires/agent-of-empires/pull/5473) by [@cwrau](https://github.com/cwrau) ([`81f0668`](https://github.com/agent-of-empires/agent-of-empires/commit/81f066867f36b2e04851c82aa7ed85ecd365b641))
- **web:** Show a retryable error when the Trash read for an opened session fails in [#5460](https://github.com/agent-of-empires/agent-of-empires/pull/5460) by [@cwrau](https://github.com/cwrau) ([`aff41ca`](https://github.com/agent-of-empires/agent-of-empires/commit/aff41ca6f4c0c202b86462539e91e73f6b70cf54))


### Features

- **plugin:** Dev installs for reserved-namespace plugins and AOE_NODE for build steps in [#5363](https://github.com/agent-of-empires/agent-of-empires/pull/5363) by [@Seluj78](https://github.com/Seluj78) ([`abe012d`](https://github.com/agent-of-empires/agent-of-empires/commit/abe012db5fc845e00fb9c7f354ff5c5ad78cbbbb))
- **web:** Expand shared-worktree sidebar rows into their sessions in [#5128](https://github.com/agent-of-empires/agent-of-empires/pull/5128) by [@cwrau](https://github.com/cwrau) ([`8b1a7cc`](https://github.com/agent-of-empires/agent-of-empires/commit/8b1a7cc8525cc4be8949c9c6077b70cd42c265e4))


### Performance

- **acp:** Omit redundant background-agent snapshots for web in [#5443](https://github.com/agent-of-empires/agent-of-empires/pull/5443) by [@kaimo455](https://github.com/kaimo455) ([`33b3a60`](https://github.com/agent-of-empires/agent-of-empires/commit/33b3a60e8d8ebac2ff6ff3f674bd726ac66cd55b))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.22.1...v1.22.2
## [1.22.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.22.1) - 2026-11-06



### Bug Fixes

- **web:** Stop retrying an unknown profile's agent list and key the list by profile in [#5279](https://github.com/agent-of-empires/agent-of-empires/pull/5279) by [@klubrake](https://github.com/klubrake) ([`259bdfb`](https://github.com/agent-of-empires/agent-of-empires/commit/259bdfb5527b687c608bec3413716b8f3ec7c5de))
- **tui:** Keep hidden shortcut bar stable on ctrl-c in [#5378](https://github.com/agent-of-empires/agent-of-empires/pull/5378) by [@a81x](https://github.com/a81x) ([`402e345`](https://github.com/agent-of-empires/agent-of-empires/commit/402e3459b2e9e3dc54bf0880b15d08b93c51c8c3))
- **web:** Hide write actions until /api/about answers, with a Retry notice in [#5375](https://github.com/agent-of-empires/agent-of-empires/pull/5375) by [@klubrake](https://github.com/klubrake) ([`431387c`](https://github.com/agent-of-empires/agent-of-empires/commit/431387c0318e1421a3e5dd49449fc9c9c192da5a))
- **acp:** Settle tools opened before cursor attachment in [#5182](https://github.com/agent-of-empires/agent-of-empires/pull/5182) by [@jerome-benoit](https://github.com/jerome-benoit) ([`eea79f9`](https://github.com/agent-of-empires/agent-of-empires/commit/eea79f97ae471b3240c8daae98cfe33fb684086f))
- **server,web:** Classify always-Yolo by the view a session runs in in [#5367](https://github.com/agent-of-empires/agent-of-empires/pull/5367) by [@klubrake](https://github.com/klubrake) ([`64cd7b9`](https://github.com/agent-of-empires/agent-of-empires/commit/64cd7b914bf86859c529cbbed433972dfa36127e))


### Features

- **plugin:** Deep links into plugin pages via ?link= and notification link in [#5119](https://github.com/agent-of-empires/agent-of-empires/pull/5119) by [@cwrau](https://github.com/cwrau) ([`8c10201`](https://github.com/agent-of-empires/agent-of-empires/commit/8c10201e216466a07141abd60536cfdc58d3ecfb))
- **cli:** Create sessions through the daemon in [#5165](https://github.com/agent-of-empires/agent-of-empires/pull/5165) by [@jerome-benoit](https://github.com/jerome-benoit) ([`ac8ff73`](https://github.com/agent-of-empires/agent-of-empires/commit/ac8ff731f1fcbd1af010bb52fa5aecb900d8fd86))
- **web:** Search models and reveal the current selection in [#4894](https://github.com/agent-of-empires/agent-of-empires/pull/4894) by [@kaimo455](https://github.com/kaimo455) ([`2665f2e`](https://github.com/agent-of-empires/agent-of-empires/commit/2665f2e6c39fb0a10764b419845ad3cac4d622bc))
- **web:** Restart a Structured view start in progress from the dashboard in [#5282](https://github.com/agent-of-empires/agent-of-empires/pull/5282) by [@klubrake](https://github.com/klubrake) ([`1006a3b`](https://github.com/agent-of-empires/agent-of-empires/commit/1006a3b3b52fdf84759c48e90f08d0340ac3f839))
- **sessions:** Accept a parent on HTTP create, and expose the create and capture paths in [#5244](https://github.com/agent-of-empires/agent-of-empires/pull/5244) by [@klubrake](https://github.com/klubrake) ([`f1708c9`](https://github.com/agent-of-empires/agent-of-empires/commit/f1708c92d1c1ae4d663010b5679e9b469cf7b4d0))
- **systemd:** Give every session its own slice under its profile slice in [#5124](https://github.com/agent-of-empires/agent-of-empires/pull/5124) by [@cwrau](https://github.com/cwrau) ([`bbe8e66`](https://github.com/agent-of-empires/agent-of-empires/commit/bbe8e66627a7023e67dc44f631f53d827f33e51a))
- **acp:** Default structured_view to auto in [#5424](https://github.com/agent-of-empires/agent-of-empires/pull/5424) by [@Copilot](https://github.com/Copilot) ([`1241fda`](https://github.com/agent-of-empires/agent-of-empires/commit/1241fdadddcb8680642667c8a7e8bb99f545bd8b))


### Performance

- **server:** Compress /api JSON responses with gzip and zstd in [#5356](https://github.com/agent-of-empires/agent-of-empires/pull/5356) by [@cwrau](https://github.com/cwrau) ([`d64e705`](https://github.com/agent-of-empires/agent-of-empires/commit/d64e7058e3cc8cd2b2b9a135c0c9003f8d1c44d7))
- **web:** Revalidate session and plugin polls and load trash on demand in [#5355](https://github.com/agent-of-empires/agent-of-empires/pull/5355) by [@cwrau](https://github.com/cwrau) ([`9a187af`](https://github.com/agent-of-empires/agent-of-empires/commit/9a187af0091280ba90c8f6b695ee49983d194c80))



### New Contributors

- [@Copilot](https://github.com/Copilot) made their first contribution in [#5424](https://github.com/agent-of-empires/agent-of-empires/pull/5424)
- [@kaimo455](https://github.com/kaimo455) made their first contribution in [#4894](https://github.com/agent-of-empires/agent-of-empires/pull/4894)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.22.0...v1.22.1
## [1.22.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.22.0) - 2026-11-05



### Bug Fixes

- **web:** Show a Read card's output media inside its collapsible body in [#4764](https://github.com/agent-of-empires/agent-of-empires/pull/4764) by [@cwrau](https://github.com/cwrau) ([`2002258`](https://github.com/agent-of-empires/agent-of-empires/commit/20022588ffe609b6b2d4ac5a8ecbba20c3e7f055))
- **web:** Keep structured diffs on tool cards and diff memory edits in [#4791](https://github.com/agent-of-empires/agent-of-empires/pull/4791) by [@cwrau](https://github.com/cwrau) ([`8a4519f`](https://github.com/agent-of-empires/agent-of-empires/commit/8a4519f56a00eba6f6ea8e53f5f720acd6d6e460))
- **acp:** Name the configured agent PATH when its adapter is missing in [#4801](https://github.com/agent-of-empires/agent-of-empires/pull/4801) by [@klubrake](https://github.com/klubrake) ([`5261f36`](https://github.com/agent-of-empires/agent-of-empires/commit/5261f36ed3cfb152be7b221179a8eaf53a762276))
- **server:** Drop the release-only unused Instance import in [#4809](https://github.com/agent-of-empires/agent-of-empires/pull/4809) by [@njbrake](https://github.com/njbrake) ([`2998e2d`](https://github.com/agent-of-empires/agent-of-empires/commit/2998e2d6f2be48b86d296bd84667666f18d4f6d3))
- **acp:** Keep the session running while a background task is open in [#4618](https://github.com/agent-of-empires/agent-of-empires/pull/4618) by [@cwrau](https://github.com/cwrau) ([`168055a`](https://github.com/agent-of-empires/agent-of-empires/commit/168055a6a40bf0f98d9d6b5e264c4c57badd4fcb))
- **session:** Carry a fork parent's transcript onto the child's Claude store in [#4774](https://github.com/agent-of-empires/agent-of-empires/pull/4774) by [@Seluj78](https://github.com/Seluj78) ([`a1ae33d`](https://github.com/agent-of-empires/agent-of-empires/commit/a1ae33d925a62cb54283ee6320b41378ca770c41))
- **session:** Require the Claude config root for set-session-id --store in [#4768](https://github.com/agent-of-empires/agent-of-empires/pull/4768) by [@Seluj78](https://github.com/Seluj78) ([`3185798`](https://github.com/agent-of-empires/agent-of-empires/commit/3185798acce013b5ece736c3bb520ce571853242))
- **deps:** Patch ctutils constant-time operations in [#4889](https://github.com/agent-of-empires/agent-of-empires/pull/4889) by [@jerome-benoit](https://github.com/jerome-benoit) ([`34036c3`](https://github.com/agent-of-empires/agent-of-empires/commit/34036c3c040db920e92ef62fc23376ad24d0db01))
- **acp:** Bump claude-agent-acp to 0.94.0 so structured fork can prompt in [#4800](https://github.com/agent-of-empires/agent-of-empires/pull/4800) by [@Seluj78](https://github.com/Seluj78) ([`8338efc`](https://github.com/agent-of-empires/agent-of-empires/commit/8338efca80bf3e1a629d526b33028c4073853c9a))
- **pi:** Resume a row with an id but no recorded path from its transcript in [#4835](https://github.com/agent-of-empires/agent-of-empires/pull/4835) by [@Seluj78](https://github.com/Seluj78) ([`d76b664`](https://github.com/agent-of-empires/agent-of-empires/commit/d76b664e35120527505b9393e2b10512bbb024b4))
- **containers:** Name the configured runtime in image pull errors in [#4826](https://github.com/agent-of-empires/agent-of-empires/pull/4826) by [@Seluj78](https://github.com/Seluj78) ([`d38a2c5`](https://github.com/agent-of-empires/agent-of-empires/commit/d38a2c550cdf0c61cf4eb611feedffe1812b0b75))
- **bench:** Record quit wait timeouts as failed runs in [#4819](https://github.com/agent-of-empires/agent-of-empires/pull/4819) by [@Seluj78](https://github.com/Seluj78) ([`7d44c84`](https://github.com/agent-of-empires/agent-of-empires/commit/7d44c843240432c7c4dd7bd90ba16b1c2a7faaa6))
- **worktree:** Make a relative .git pointer absolute before git worktree move in [#4769](https://github.com/agent-of-empires/agent-of-empires/pull/4769) by [@Seluj78](https://github.com/Seluj78) ([`0400f17`](https://github.com/agent-of-empires/agent-of-empires/commit/0400f1748a179b839d86243e9024a05e24d9e0b2))
- **tui:** Say what a web dashboard restart does to signed-in devices in [#4656](https://github.com/agent-of-empires/agent-of-empires/pull/4656) by [@klubrake](https://github.com/klubrake) ([`f94c89c`](https://github.com/agent-of-empires/agent-of-empires/commit/f94c89ca5bb925ea2ac52242d788246ca5ba0f51))
- **deps:** Bump p256 to 0.14 for RUSTSEC-2026-0387 in [#4901](https://github.com/agent-of-empires/agent-of-empires/pull/4901) by [@Seluj78](https://github.com/Seluj78) ([`668ab34`](https://github.com/agent-of-empires/agent-of-empires/commit/668ab34af5e3516bc0427f1bba919f6ae9d151cd))
- **tui:** Move serve dialog daemon probes off the UI thread in [#4773](https://github.com/agent-of-empires/agent-of-empires/pull/4773) by [@Seluj78](https://github.com/Seluj78) ([`9acc1cf`](https://github.com/agent-of-empires/agent-of-empires/commit/9acc1cf06738ed0c6ec8cf477e7cc2de4aaa4d64))
- **sandbox:** Adopt the live container workdir over a stale pin in [#4833](https://github.com/agent-of-empires/agent-of-empires/pull/4833) by [@Seluj78](https://github.com/Seluj78) ([`79a1e93`](https://github.com/agent-of-empires/agent-of-empires/commit/79a1e930e7ba53fdb73702bcfa3a1ddcea668e9a))
- **update:** Give Nix installs a command that updates them in [#4931](https://github.com/agent-of-empires/agent-of-empires/pull/4931) by [@Seluj78](https://github.com/Seluj78) ([`2135d3a`](https://github.com/agent-of-empires/agent-of-empires/commit/2135d3ac7bd8a96a4b7dba22d996c33b3210e6be))
- **daemon:** Stop trusting group-writable ancestors of the socket dir in [#4929](https://github.com/agent-of-empires/agent-of-empires/pull/4929) by [@Seluj78](https://github.com/Seluj78) ([`7ee49af`](https://github.com/agent-of-empires/agent-of-empires/commit/7ee49af3942e118d749880726f0508952e253fc9))
- **serve:** Retry transient lifecycle snapshot read failures with a bounded budget in [#4938](https://github.com/agent-of-empires/agent-of-empires/pull/4938) by [@Seluj78](https://github.com/Seluj78) ([`0105455`](https://github.com/agent-of-empires/agent-of-empires/commit/010545588b2d1185dd16b55557e1269fa25c0564))
- **session:** Release the create spawn reservation when a stop cancels it in [#4940](https://github.com/agent-of-empires/agent-of-empires/pull/4940) by [@Seluj78](https://github.com/Seluj78) ([`5f4bcc3`](https://github.com/agent-of-empires/agent-of-empires/commit/5f4bcc3e056ab60b0a7b44efcedebf4818f4ec50))
- **serve:** Quiesce structured worker on profile-only session move in [#4939](https://github.com/agent-of-empires/agent-of-empires/pull/4939) by [@Seluj78](https://github.com/Seluj78) ([`815ebf8`](https://github.com/agent-of-empires/agent-of-empires/commit/815ebf8d9e1c43b9fb98b443f780117aac5636c7))
- **plugin:** Send worktree_path in sessions.list workspace_repos in [#4946](https://github.com/agent-of-empires/agent-of-empires/pull/4946) by [@Seluj78](https://github.com/Seluj78) ([`2fe6446`](https://github.com/agent-of-empires/agent-of-empires/commit/2fe64466b512e171fdc6df4ff1d128340d112700))
- **acp:** Keep agent message boundaries so back-to-back messages don't run together in [#4765](https://github.com/agent-of-empires/agent-of-empires/pull/4765) by [@klubrake](https://github.com/klubrake) ([`895ec13`](https://github.com/agent-of-empires/agent-of-empires/commit/895ec13ca0fc11c78578606b7ed2352bee9df843))
- **web:** Swallow only the drag's own click after a sidebar reorder in [#4771](https://github.com/agent-of-empires/agent-of-empires/pull/4771) by [@klubrake](https://github.com/klubrake) ([`76d74db`](https://github.com/agent-of-empires/agent-of-empires/commit/76d74dbfc7f739239752a3a982a941f72152705c))
- **server:** Refuse a structured session whose ACP adapter isn't installed in [#4802](https://github.com/agent-of-empires/agent-of-empires/pull/4802) by [@klubrake](https://github.com/klubrake) ([`6793a51`](https://github.com/agent-of-empires/agent-of-empires/commit/6793a51cc5d05b0a4045dd234581e68376024cd6))
- **serve:** Preserve passphrase on local restart in [#4900](https://github.com/agent-of-empires/agent-of-empires/pull/4900) by [@jerome-benoit](https://github.com/jerome-benoit) ([`7dc467f`](https://github.com/agent-of-empires/agent-of-empires/commit/7dc467f8916e17cc3d46a062f231abb2f9bb8880))
- **acp:** Surface storage failures on agent switch and selector picks in [#4775](https://github.com/agent-of-empires/agent-of-empires/pull/4775) by [@Seluj78](https://github.com/Seluj78) ([`bdd87ee`](https://github.com/agent-of-empires/agent-of-empires/commit/bdd87eeea0c99c3a1de89dc89b573d67474bb97d))
- **acp:** Refuse a crash respawn for an archived or trashed session in [#4829](https://github.com/agent-of-empires/agent-of-empires/pull/4829) by [@Seluj78](https://github.com/Seluj78) ([`9da4c3f`](https://github.com/agent-of-empires/agent-of-empires/commit/9da4c3fdaa34a8609a5530e67ef3418006b12f62))
- **web:** Settings residuals for plugin cache, refresh warning and theme outcome in [#4767](https://github.com/agent-of-empires/agent-of-empires/pull/4767) by [@Seluj78](https://github.com/Seluj78) ([`dc42f17`](https://github.com/agent-of-empires/agent-of-empires/commit/dc42f17c3c37f3b9dcce65ea4508a815fd122fbd))
- **web:** Linkify URLs on the logical line before wrapping in [#4820](https://github.com/agent-of-empires/agent-of-empires/pull/4820) by [@Seluj78](https://github.com/Seluj78) ([`43c920a`](https://github.com/agent-of-empires/agent-of-empires/commit/43c920a9543454ac01c22d019d9673c6e4f0e700))
- **web:** Keep keyboard focus inside the About dialog in [#4927](https://github.com/agent-of-empires/agent-of-empires/pull/4927) by [@Seluj78](https://github.com/Seluj78) ([`67df2a3`](https://github.com/agent-of-empires/agent-of-empires/commit/67df2a353a04375735049e0ecc50dac9dc71cbb3))
- **web:** Clear previous session diff state while the next one loads in [#4926](https://github.com/agent-of-empires/agent-of-empires/pull/4926) by [@Seluj78](https://github.com/Seluj78) ([`5c2ac7a`](https://github.com/agent-of-empires/agent-of-empires/commit/5c2ac7aeae420f1cadd4b6385eeb0df5ff38c278))
- **web:** Keep the startup error screen's secondary text readable in light themes in [#4932](https://github.com/agent-of-empires/agent-of-empires/pull/4932) by [@Seluj78](https://github.com/Seluj78) ([`02e46f5`](https://github.com/agent-of-empires/agent-of-empires/commit/02e46f505d89b8270f7d54bc986fe3ee17789d1c))
- **web:** Use brand tint for selected items so Latte clears 4.5:1 in [#4928](https://github.com/agent-of-empires/agent-of-empires/pull/4928) by [@Seluj78](https://github.com/Seluj78) ([`6e6f9f5`](https://github.com/agent-of-empires/agent-of-empires/commit/6e6f9f55e3b199adffd73dfff316ee1641b053e9))
- **session:** Report Busy consistently across CLI, TUI and HTTP delete paths in [#4925](https://github.com/agent-of-empires/agent-of-empires/pull/4925) by [@Seluj78](https://github.com/Seluj78) ([`886b11b`](https://github.com/agent-of-empires/agent-of-empires/commit/886b11b6d0f858761c34f883eef279a5308a67a3))
- **worktree:** Report a degraded outcome when relocation leaves git broken in [#4824](https://github.com/agent-of-empires/agent-of-empires/pull/4824) by [@Seluj78](https://github.com/Seluj78) ([`f239451`](https://github.com/agent-of-empires/agent-of-empires/commit/f239451d58cd169f1b3097c8bab035fb01fc3095))
- **acp:** Don't report install_allowed for a stopped sandbox container in [#4923](https://github.com/agent-of-empires/agent-of-empires/pull/4923) by [@Seluj78](https://github.com/Seluj78) ([`7563c85`](https://github.com/agent-of-empires/agent-of-empires/commit/7563c8520920ad280e45ea7223e1df0539bb2d5d))
- **serve:** Retry worker resume when launch prep races in [#4951](https://github.com/agent-of-empires/agent-of-empires/pull/4951) by [@Seluj78](https://github.com/Seluj78) ([`cb7afe3`](https://github.com/agent-of-empires/agent-of-empires/commit/cb7afe33933c114d6a509f31eff2e1beeaf932df))
- **storage:** Validate handoffs without null rewrites in [#4884](https://github.com/agent-of-empires/agent-of-empires/pull/4884) by [@jerome-benoit](https://github.com/jerome-benoit) ([`4eb5065`](https://github.com/agent-of-empires/agent-of-empires/commit/4eb50655228e6dea5c0b4415f44a3bab71f89499))
- **web:** Name the agent's own login step in the startup auth banner in [#4963](https://github.com/agent-of-empires/agent-of-empires/pull/4963) by [@Seluj78](https://github.com/Seluj78) ([`446fa2e`](https://github.com/agent-of-empires/agent-of-empires/commit/446fa2ebeb5991a658766a0ac996ca54e3c98bf8))
- **acp:** Run the switched agent's tool when moving to terminal view in [#4966](https://github.com/agent-of-empires/agent-of-empires/pull/4966) by [@Seluj78](https://github.com/Seluj78) ([`5551227`](https://github.com/agent-of-empires/agent-of-empires/commit/5551227d53f37b0f1a5f5667fca31288cfc1564a))
- **acp:** Keep elicitation suppression when the transcript fold starts mid-question in [#4965](https://github.com/agent-of-empires/agent-of-empires/pull/4965) by [@Seluj78](https://github.com/Seluj78) ([`20e0af2`](https://github.com/agent-of-empires/agent-of-empires/commit/20e0af2620f1a65abe82a1b450016fe115453a11))
- **server:** Refuse a missing relative ACP adapter in an existing project in [#4971](https://github.com/agent-of-empires/agent-of-empires/pull/4971) by [@Seluj78](https://github.com/Seluj78) ([`60f0031`](https://github.com/agent-of-empires/agent-of-empires/commit/60f0031d83677cc1c633472be0e3d81e4d4f04a7))
- **web:** Keep top banners' dismiss "×" and push-health text readable in [#4973](https://github.com/agent-of-empires/agent-of-empires/pull/4973) by [@Seluj78](https://github.com/Seluj78) ([`ef9f72f`](https://github.com/agent-of-empires/agent-of-empires/commit/ef9f72f873c9900ae01a8de46c8f08d3156b7202))
- **acp:** Name the missing aoe binary when the runner cannot spawn in [#4974](https://github.com/agent-of-empires/agent-of-empires/pull/4974) by [@Seluj78](https://github.com/Seluj78) ([`b327e0b`](https://github.com/agent-of-empires/agent-of-empires/commit/b327e0bf10f9201fc79098bd8a88ab5c04dc8d2a))
- **acp:** Do not park a turn that extra usage covers in [#4985](https://github.com/agent-of-empires/agent-of-empires/pull/4985) by [@Seluj78](https://github.com/Seluj78) ([`48f2c2c`](https://github.com/agent-of-empires/agent-of-empires/commit/48f2c2c69720cd2868f5abb15771b06fb5406718))
- Bind scope absence to canonical runtime in [#4897](https://github.com/agent-of-empires/agent-of-empires/pull/4897) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e210020`](https://github.com/agent-of-empires/agent-of-empires/commit/e21002059ce5db63eb79a2d0c798c3d360e8c5f0))
- **cli:** Require daemon-backed runtime reads in [#4886](https://github.com/agent-of-empires/agent-of-empires/pull/4886) by [@jerome-benoit](https://github.com/jerome-benoit) ([`81d4672`](https://github.com/agent-of-empires/agent-of-empires/commit/81d4672a846798d0a9b02183d9dce83ea6bf6917))
- **web:** Serve one display name per Agent from the server in [#4984](https://github.com/agent-of-empires/agent-of-empires/pull/4984) by [@Seluj78](https://github.com/Seluj78) ([`f177cf0`](https://github.com/agent-of-empires/agent-of-empires/commit/f177cf07efece2b36a6fa29baf40d94defb605b0))
- **web:** Defer first layout persistence until repository status is known in [#4986](https://github.com/agent-of-empires/agent-of-empires/pull/4986) by [@Seluj78](https://github.com/Seluj78) ([`5470078`](https://github.com/agent-of-empires/agent-of-empires/commit/54700782b9aaed77d578b34f4f89806a5ed7fef5))
- **acp:** Persist observed store so a dormant session switches to terminal in [#4989](https://github.com/agent-of-empires/agent-of-empires/pull/4989) by [@Seluj78](https://github.com/Seluj78) ([`c3217e7`](https://github.com/agent-of-empires/agent-of-empires/commit/c3217e741cdabbe6df2138ff9fa4251451476221))
- **server:** Carry elevation_required code on auth 403s and share one credential selector in [#4987](https://github.com/agent-of-empires/agent-of-empires/pull/4987) by [@Seluj78](https://github.com/Seluj78) ([`9786e94`](https://github.com/agent-of-empires/agent-of-empires/commit/9786e94e8458f9da37e1d1aee17c861ec2162559))
- **server:** Restore mutation policy boundaries in [#4882](https://github.com/agent-of-empires/agent-of-empires/pull/4882) by [@jerome-benoit](https://github.com/jerome-benoit) ([`00e2db8`](https://github.com/agent-of-empires/agent-of-empires/commit/00e2db8d9b9e8343751021845689d1ee6a4856d6))
- **session:** Keep a shared worktree in place when trashing a session in [#4983](https://github.com/agent-of-empires/agent-of-empires/pull/4983) by [@Seluj78](https://github.com/Seluj78) ([`16cfdfd`](https://github.com/agent-of-empires/agent-of-empires/commit/16cfdfd0beec081d0f0d44d9805a624b89f8d83c))
- **acp:** Keep the idle reaper off starting workers and restore acp logs in [#4993](https://github.com/agent-of-empires/agent-of-empires/pull/4993) by [@Seluj78](https://github.com/Seluj78) ([`ae2940c`](https://github.com/agent-of-empires/agent-of-empires/commit/ae2940c5eadcc1e414cd15429b95677988660ed2))
- **tui:** Restart keeps launch policy, defers passphrase save, honest link copy in [#5009](https://github.com/agent-of-empires/agent-of-empires/pull/5009) by [@Seluj78](https://github.com/Seluj78) ([`05cefe2`](https://github.com/agent-of-empires/agent-of-empires/commit/05cefe20ac0169249220d2b42b1beba163454c14))
- Make startup recovery wake opt-in in [#4921](https://github.com/agent-of-empires/agent-of-empires/pull/4921) by [@jerome-benoit](https://github.com/jerome-benoit) ([`1495eae`](https://github.com/agent-of-empires/agent-of-empires/commit/1495eaebec29b8e6d590ec11bcbf574f8b0a9753))
- Accept wss X-Forwarded-Proto and reword the live-updates-down notice in [#5020](https://github.com/agent-of-empires/agent-of-empires/pull/5020) by [@Seluj78](https://github.com/Seluj78) ([`84c800c`](https://github.com/agent-of-empires/agent-of-empires/commit/84c800c8a7281b050f4a0f568df26c91d7a31419))
- **deps:** Bump pulldown-cmark to 0.13.5 for RUSTSEC-2026-0414 in [#5033](https://github.com/agent-of-empires/agent-of-empires/pull/5033) by [@klubrake](https://github.com/klubrake) ([`d1f5775`](https://github.com/agent-of-empires/agent-of-empires/commit/d1f57750e5900bc121f1676c51f867531644d358))
- **acp:** Export agent_config_dir for new host structured workers in [#4980](https://github.com/agent-of-empires/agent-of-empires/pull/4980) by [@Seluj78](https://github.com/Seluj78) ([`8513715`](https://github.com/agent-of-empires/agent-of-empires/commit/851371512087e1e42e150cf1005991e4bfe60983))
- **web:** Let a project's new session fall back to the profile default agent in [#5026](https://github.com/agent-of-empires/agent-of-empires/pull/5026) by [@Seluj78](https://github.com/Seluj78) ([`249a5ec`](https://github.com/agent-of-empires/agent-of-empires/commit/249a5ece84e6414bbb2987b9843cec1cff973a05))
- **process:** Stop double-signalling the macOS runner root in [#5037](https://github.com/agent-of-empires/agent-of-empires/pull/5037) by [@njbrake](https://github.com/njbrake) ([`31bca32`](https://github.com/agent-of-empires/agent-of-empires/commit/31bca3251924b51abf047fdb06a2a9fbd7d7cd12))
- **worktree:** Treat a bare repo named .git as its parent's project root in [#5024](https://github.com/agent-of-empires/agent-of-empires/pull/5024) by [@Seluj78](https://github.com/Seluj78) ([`60fe925`](https://github.com/agent-of-empires/agent-of-empires/commit/60fe925eca06d562be717dc17e085e4acdbde663))
- **deps:** Pin unicode-width to 0.2.2 so halfwidth dakuten are not counted twice in [#5035](https://github.com/agent-of-empires/agent-of-empires/pull/5035) by [@njbrake](https://github.com/njbrake) ([`e50d704`](https://github.com/agent-of-empires/agent-of-empires/commit/e50d704be510f4d68a0449b3a0061c841f09b8f2))
- **web:** Say the Daemon holds queued messages in the strip's tooltip in [#5015](https://github.com/agent-of-empires/agent-of-empires/pull/5015) by [@klubrake](https://github.com/klubrake) ([`4d4b9c1`](https://github.com/agent-of-empires/agent-of-empires/commit/4d4b9c1c0b56c47bf29a648fd7780271ca7d3ed1))
- **web:** Don't flash the startup line for an older Session while it loads in [#4957](https://github.com/agent-of-empires/agent-of-empires/pull/4957) by [@klubrake](https://github.com/klubrake) ([`07a88a8`](https://github.com/agent-of-empires/agent-of-empires/commit/07a88a80d51770359112dc5ea84590e1bda951d2))
- **web:** Make the sidebar Projects section consistent with the headers above it in [#5006](https://github.com/agent-of-empires/agent-of-empires/pull/5006) by [@klubrake](https://github.com/klubrake) ([`d904abd`](https://github.com/agent-of-empires/agent-of-empires/commit/d904abd9567c7c2ae2267457d2a1d5e0d6b92353))
- **web:** Finish the sidebar keyboard model's loose ends in [#5032](https://github.com/agent-of-empires/agent-of-empires/pull/5032) by [@klubrake](https://github.com/klubrake) ([`c0c0fb3`](https://github.com/agent-of-empires/agent-of-empires/commit/c0c0fb393454bc00b0e866a03221d71563eee022))
- **session:** Never preclean a sandbox without a managed worktree in [#5029](https://github.com/agent-of-empires/agent-of-empires/pull/5029) by [@Seluj78](https://github.com/Seluj78) ([`e83da88`](https://github.com/agent-of-empires/agent-of-empires/commit/e83da88452d65b3a6d80dd1443bba0ae546a8d23))
- **runtime:** Create safe application ancestors in [#4883](https://github.com/agent-of-empires/agent-of-empires/pull/4883) by [@jerome-benoit](https://github.com/jerome-benoit) ([`90a6381`](https://github.com/agent-of-empires/agent-of-empires/commit/90a6381fa90dfc1f03c7e3a23364aae35c9bab25))
- **session:** Remove a purged worktree outside the store locks in [#4496](https://github.com/agent-of-empires/agent-of-empires/pull/4496) by [@Eric162](https://github.com/Eric162) ([`ce52748`](https://github.com/agent-of-empires/agent-of-empires/commit/ce52748ae6c6e08f96410ffaa64a31d3ff122c22))
- **web:** Preserve chat text selection during drawer swipes in [#5060](https://github.com/agent-of-empires/agent-of-empires/pull/5060) by [@ness001](https://github.com/ness001) ([`863dd0b`](https://github.com/agent-of-empires/agent-of-empires/commit/863dd0bf69637a1c874a5e11c7f04016300e14bd))
- **plugin:** Require runtime worker capability in [#5010](https://github.com/agent-of-empires/agent-of-empires/pull/5010) by [@jerome-benoit](https://github.com/jerome-benoit) ([`489fe44`](https://github.com/agent-of-empires/agent-of-empires/commit/489fe44f3de27c118702e715340eee88c50bbc0f))
- **deps:** Bump libz-sys to 1.1.31 for RUSTSEC-2026-0418 in [#5071](https://github.com/agent-of-empires/agent-of-empires/pull/5071) by [@Seluj78](https://github.com/Seluj78) ([`c42110d`](https://github.com/agent-of-empires/agent-of-empires/commit/c42110d4a5622bf9056ee95f1ce6f4247fb9fad5))
- **deps:** Bump libz-sys to 1.1.31 for RUSTSEC-2026-0418 in [#5070](https://github.com/agent-of-empires/agent-of-empires/pull/5070) by [@klubrake](https://github.com/klubrake) ([`796d9df`](https://github.com/agent-of-empires/agent-of-empires/commit/796d9df44d910250a8f3e4257e9efdbed5cc5c21))
- **sandbox:** Refresh stored container ID when reusing a live container in [#5068](https://github.com/agent-of-empires/agent-of-empires/pull/5068) by [@Seluj78](https://github.com/Seluj78) ([`6455254`](https://github.com/agent-of-empires/agent-of-empires/commit/6455254ff88748afd26284e588f7e8e6e51ab999))
- **web:** Skip startup copy for a running worker on cold connect in [#5078](https://github.com/agent-of-empires/agent-of-empires/pull/5078) by [@Seluj78](https://github.com/Seluj78) ([`b7cfb33`](https://github.com/agent-of-empires/agent-of-empires/commit/b7cfb33bd55c522dff4ad17e625b615c6a2204ba))
- **worktree:** Quote the destination in git worktree repair hints in [#5081](https://github.com/agent-of-empires/agent-of-empires/pull/5081) by [@Seluj78](https://github.com/Seluj78) ([`f89f953`](https://github.com/agent-of-empires/agent-of-empires/commit/f89f95335acba4ec74033a066eac8a55160f3b1e))
- **sandbox:** Harden the sandbox image registry check in [#5073](https://github.com/agent-of-empires/agent-of-empires/pull/5073) by [@Seluj78](https://github.com/Seluj78) ([`7b7710d`](https://github.com/agent-of-empires/agent-of-empires/commit/7b7710d2d2b05ec275e3ee3864293cf3f76a707b))
- **tmux:** Stop OpenCode prose containing "approved" reading as Waiting in [#5075](https://github.com/agent-of-empires/agent-of-empires/pull/5075) by [@Seluj78](https://github.com/Seluj78) ([`d130332`](https://github.com/agent-of-empires/agent-of-empires/commit/d130332195b80bd77d042d80edca178b38310ddd))
- **daemon:** Pin the app dir by fd before tightening its permissions in [#5079](https://github.com/agent-of-empires/agent-of-empires/pull/5079) by [@Seluj78](https://github.com/Seluj78) ([`e287758`](https://github.com/agent-of-empires/agent-of-empires/commit/e287758a4300f7ec92686df3c78dce26c047f223))
- **acp:** Raise the claude-agent-acp floor to 0.99.1 and classify sessionNotFound as stale in [#5090](https://github.com/agent-of-empires/agent-of-empires/pull/5090) by [@Seluj78](https://github.com/Seluj78) ([`df2aad6`](https://github.com/agent-of-empires/agent-of-empires/commit/df2aad6bd5357fd2a1af1df987e628cfe6edbe8e))
- **serve:** Bound a Tunnel start in the Daemon and surface a hidden failure in [#4866](https://github.com/agent-of-empires/agent-of-empires/pull/4866) by [@klubrake](https://github.com/klubrake) ([`4f6167f`](https://github.com/agent-of-empires/agent-of-empires/commit/4f6167f2472573e2950d1189c23b5a1e86b62d25))
- **omp:** Preserve status during prompt history in [#5019](https://github.com/agent-of-empires/agent-of-empires/pull/5019) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9861cae`](https://github.com/agent-of-empires/agent-of-empires/commit/9861caeda91b23f0ba4f0cdabd634fa0e0341826))
- **session:** Refuse unattested managed resumes in [#4942](https://github.com/agent-of-empires/agent-of-empires/pull/4942) by [@jerome-benoit](https://github.com/jerome-benoit) ([`ef58696`](https://github.com/agent-of-empires/agent-of-empires/commit/ef58696dec463565356884b9347d131acbff4d4d))
- **process:** Handle disappearing cgroups and musl statfs types in [#5005](https://github.com/agent-of-empires/agent-of-empires/pull/5005) by [@jerome-benoit](https://github.com/jerome-benoit) ([`34ad986`](https://github.com/agent-of-empires/agent-of-empires/commit/34ad986feee5d4339b460c5f93ea2ad12d3d9db0))
- **e2e:** Isolate TUI panes from inherited daemon endpoint and token in [#5080](https://github.com/agent-of-empires/agent-of-empires/pull/5080) by [@Seluj78](https://github.com/Seluj78) ([`75094c7`](https://github.com/agent-of-empires/agent-of-empires/commit/75094c798363fdd5c9f454db87508029e527837c))
- **sandbox:** Stop the container when a structured session stops in [#5072](https://github.com/agent-of-empires/agent-of-empires/pull/5072) by [@Seluj78](https://github.com/Seluj78) ([`996a3a7`](https://github.com/agent-of-empires/agent-of-empires/commit/996a3a71d881634f35eac620c1992ed39835d766))
- **serve:** Turn off the Funnel a failed Tailscale start switched on in [#5043](https://github.com/agent-of-empires/agent-of-empires/pull/5043) by [@klubrake](https://github.com/klubrake) ([`3b7b4b7`](https://github.com/agent-of-empires/agent-of-empires/commit/3b7b4b7f96e6595d9a0a298771476045618cb95a))
- **web:** Stop masking a finished sandbox image pull when Update now never answers in [#5097](https://github.com/agent-of-empires/agent-of-empires/pull/5097) by [@klubrake](https://github.com/klubrake) ([`ff25509`](https://github.com/agent-of-empires/agent-of-empires/commit/ff255091f5a92fa5375ec05fe4f4054c0d84f94f))
- **logging:** Make debug.log diagnosable, nothing dropped and every lifecycle event and failure logged in [#5093](https://github.com/agent-of-empires/agent-of-empires/pull/5093) by [@Seluj78](https://github.com/Seluj78) ([`687771d`](https://github.com/agent-of-empires/agent-of-empires/commit/687771d9aa8915ad21c60918b54582918f4d0de5))
- **acp:** Cancel stuck starts during restart in [#4842](https://github.com/agent-of-empires/agent-of-empires/pull/4842) by [@mikemikimike](https://github.com/mikemikimike) ([`ee916d9`](https://github.com/agent-of-empires/agent-of-empires/commit/ee916d9640b6cf51aadf7f766b3b285fd9a461ff))
- **serve:** Retry an idle workerless session whose queue is stranded in [#5203](https://github.com/agent-of-empires/agent-of-empires/pull/5203) by [@Seluj78](https://github.com/Seluj78) ([`9daf6d5`](https://github.com/agent-of-empires/agent-of-empires/commit/9daf6d529f9e789f90b0ca2acd8ae08882cc6bba))
- **deps:** Bump pulldown-cmark to 0.13.6 for RUSTSEC-2026-0433 in [#5210](https://github.com/agent-of-empires/agent-of-empires/pull/5210) by [@Seluj78](https://github.com/Seluj78) ([`2066de6`](https://github.com/agent-of-empires/agent-of-empires/commit/2066de672b8502383dd4999ab94e26b76eb87622))
- **mcp:** Honor Claude's per-project disabledMcpServers when forwarding in [#5204](https://github.com/agent-of-empires/agent-of-empires/pull/5204) by [@Seluj78](https://github.com/Seluj78) ([`dd1b019`](https://github.com/agent-of-empires/agent-of-empires/commit/dd1b01910b014bfcc9c56c9b2290da49dc3f0640))
- **test:** Wait for a usable control connection when starting ACP runners in [#5213](https://github.com/agent-of-empires/agent-of-empires/pull/5213) by [@klubrake](https://github.com/klubrake) ([`b8cc649`](https://github.com/agent-of-empires/agent-of-empires/commit/b8cc649681dc42bb47cc19c3dc86ebf53fbb81f7))
- **serve:** Give a wedged Tailscale the --no-tailscale advice in the CLI pre-check too in [#5138](https://github.com/agent-of-empires/agent-of-empires/pull/5138) by [@klubrake](https://github.com/klubrake) ([`2523d82`](https://github.com/agent-of-empires/agent-of-empires/commit/2523d8225348054f2d5a1ba3105baf4411ed1a7d))
- **daemon:** Gate recovery commands on trusted ancestry in [#5140](https://github.com/agent-of-empires/agent-of-empires/pull/5140) by [@jerome-benoit](https://github.com/jerome-benoit) ([`00f0216`](https://github.com/agent-of-empires/agent-of-empires/commit/00f0216cf599ce160f0e49c6024c48f2fabc2ae8))
- **acp:** End a background task when TaskStop kills it in [#5217](https://github.com/agent-of-empires/agent-of-empires/pull/5217) by [@Seluj78](https://github.com/Seluj78) ([`2d1ee32`](https://github.com/agent-of-empires/agent-of-empires/commit/2d1ee322787c046a9edd36e6a638514e4a3e0672))
- **web:** Point the startup error banner at the dashboard's image update banner in [#5139](https://github.com/agent-of-empires/agent-of-empires/pull/5139) by [@klubrake](https://github.com/klubrake) ([`7ff57c7`](https://github.com/agent-of-empires/agent-of-empires/commit/7ff57c732c80be7baed85d481f1572d29101dd95))
- **web,server:** Say Check again starts a stopped container before a manual step in [#5215](https://github.com/agent-of-empires/agent-of-empires/pull/5215) by [@klubrake](https://github.com/klubrake) ([`e7987db`](https://github.com/agent-of-empires/agent-of-empires/commit/e7987db44b07f42a0d2552aeba43d3f531cdbdac))
- **deps:** Group vitest updates across majors in [#5229](https://github.com/agent-of-empires/agent-of-empires/pull/5229) by [@jerome-benoit](https://github.com/jerome-benoit) ([`94f9817`](https://github.com/agent-of-empires/agent-of-empires/commit/94f9817d2ab05ed8b13228247d805632727d3046))
- **session:** Clarify pi and omp transcript refusals in [#5199](https://github.com/agent-of-empires/agent-of-empires/pull/5199) by [@jerome-benoit](https://github.com/jerome-benoit) ([`6b406fe`](https://github.com/agent-of-empires/agent-of-empires/commit/6b406fe814b5a2962f631356d3439319f415ef42))
- **web:** Tell the user when another client owns the pane pipe in [#4823](https://github.com/agent-of-empires/agent-of-empires/pull/4823) by [@Seluj78](https://github.com/Seluj78) ([`44c1336`](https://github.com/agent-of-empires/agent-of-empires/commit/44c133669ba5dc1580b56cc174ad6e0ce325c174))
- **serve:** Say daemon startup is unconfirmed, with PID and log path in [#5260](https://github.com/agent-of-empires/agent-of-empires/pull/5260) by [@Seluj78](https://github.com/Seluj78) ([`b30df9b`](https://github.com/agent-of-empires/agent-of-empires/commit/b30df9bf6fc6491090e674e95227103abcd0de2d))
- **acp:** Align native Codex MCP discovery with the launch directory in [#5247](https://github.com/agent-of-empires/agent-of-empires/pull/5247) by [@Seluj78](https://github.com/Seluj78) ([`5e6721a`](https://github.com/agent-of-empires/agent-of-empires/commit/5e6721aa26f3dc2209939f6e99c501a0a934f2ed))
- **process:** Capture the legacy scope boundary once per resolution in [#5234](https://github.com/agent-of-empires/agent-of-empires/pull/5234) by [@Seluj78](https://github.com/Seluj78) ([`3e8c941`](https://github.com/agent-of-empires/agent-of-empires/commit/3e8c941de448d2bf95dbd9add7ad475b83f3771a))
- **serve:** Let the Daemon stop before the launcher kills it on a readiness timeout in [#5259](https://github.com/agent-of-empires/agent-of-empires/pull/5259) by [@Seluj78](https://github.com/Seluj78) ([`e083098`](https://github.com/agent-of-empires/agent-of-empires/commit/e0830982c12441bc0a568a03f1fe6a0667ef4be2))
- **worktree:** Revalidate cleanup candidates after the confirmation prompt in [#5263](https://github.com/agent-of-empires/agent-of-empires/pull/5263) by [@Seluj78](https://github.com/Seluj78) ([`ebd5a77`](https://github.com/agent-of-empires/agent-of-empires/commit/ebd5a77484c0d2f00cfef717ca925430650e1d12))
- **daemon:** Name the highest unsafe runtime ancestor in [#5255](https://github.com/agent-of-empires/agent-of-empires/pull/5255) by [@jerome-benoit](https://github.com/jerome-benoit) ([`8ffb41a`](https://github.com/agent-of-empires/agent-of-empires/commit/8ffb41a40249e82e276a48b8524493c8c959f67b))
- **web:** Clear seeded model and effort when the wizard agent changes in [#5265](https://github.com/agent-of-empires/agent-of-empires/pull/5265) by [@Seluj78](https://github.com/Seluj78) ([`7935c8d`](https://github.com/agent-of-empires/agent-of-empires/commit/7935c8dbeb6e7b6a7d88da04c299f8907bd6b0b5))
- **acp:** Drop live user_message_chunk echoes in structured view in [#5267](https://github.com/agent-of-empires/agent-of-empires/pull/5267) by [@Seluj78](https://github.com/Seluj78) ([`3ee804f`](https://github.com/agent-of-empires/agent-of-empires/commit/3ee804f920e16cb5c984d9493e61228fc7eeef4a))
- **web:** Focus the paired terminal the reveal picked, not the other dock's in [#5246](https://github.com/agent-of-empires/agent-of-empires/pull/5246) by [@klubrake](https://github.com/klubrake) ([`1c33f57`](https://github.com/agent-of-empires/agent-of-empires/commit/1c33f57945e89e085ebc39cfd0efd4faf46a98ce))
- **server:** Report a create-ready flag that counts the served profile's preparation hooks in [#5120](https://github.com/agent-of-empires/agent-of-empires/pull/5120) by [@klubrake](https://github.com/klubrake) ([`7843a5e`](https://github.com/agent-of-empires/agent-of-empires/commit/7843a5ef66d6532ebaa8b5c3ad9bcd8c44926fec))


### Features

- **cli:** Auto-start a local daemon from the CLI and TUI in [#4778](https://github.com/agent-of-empires/agent-of-empires/pull/4778) by [@Seluj78](https://github.com/Seluj78) ([`cf7cd22`](https://github.com/agent-of-empires/agent-of-empires/commit/cf7cd22fa7bbae3847090001bdc5337a21a9d81a))
- **web:** Keep recent structured views mounted behind a setting in [#4777](https://github.com/agent-of-empires/agent-of-empires/pull/4777) by [@Seluj78](https://github.com/Seluj78) ([`f24534e`](https://github.com/agent-of-empires/agent-of-empires/commit/f24534e8b56b19d12947adb9d796329a1094cf18))
- **plugin:** Push session.lifecycle.changed to workers in [#4603](https://github.com/agent-of-empires/agent-of-empires/pull/4603) by [@cwrau](https://github.com/cwrau) ([`298fc2d`](https://github.com/agent-of-empires/agent-of-empires/commit/298fc2d1c0383b70fa390bfbc4ca3aef6dfb9a02))
- **cli:** Add aoe session wait to block on agent activity status in [#4766](https://github.com/agent-of-empires/agent-of-empires/pull/4766) by [@Seluj78](https://github.com/Seluj78) ([`4f72cb0`](https://github.com/agent-of-empires/agent-of-empires/commit/4f72cb0273fa31a73d453284304b47c74f982477))
- **tui:** Drive session lifecycle from the daemon runtime in [#4009](https://github.com/agent-of-empires/agent-of-empires/pull/4009) by [@jerome-benoit](https://github.com/jerome-benoit) ([`94995c3`](https://github.com/agent-of-empires/agent-of-empires/commit/94995c3b9f4a4a493b0e884e3bf5239d3885620b))
- **server:** Report the install method and update command in update-status in [#4822](https://github.com/agent-of-empires/agent-of-empires/pull/4822) by [@klubrake](https://github.com/klubrake) ([`c84d8e9`](https://github.com/agent-of-empires/agent-of-empires/commit/c84d8e9938a1b9a8aff0df5560f5360bc4e970dd))
- **web:** Add install and switch-view actions to the structured startup banner in [#4803](https://github.com/agent-of-empires/agent-of-empires/pull/4803) by [@klubrake](https://github.com/klubrake) ([`2338c20`](https://github.com/agent-of-empires/agent-of-empires/commit/2338c20666a83aadc3f4960aefbdf0811139a43b))
- **cli:** Add aoe daemon verbs and document OS service units in [#4831](https://github.com/agent-of-empires/agent-of-empires/pull/4831) by [@Seluj78](https://github.com/Seluj78) ([`09fc081`](https://github.com/agent-of-empires/agent-of-empires/commit/09fc081f570b2e261fa5c902d0887a57f11a4311))
- **cli:** Route group create and delete through the daemon in [#4832](https://github.com/agent-of-empires/agent-of-empires/pull/4832) by [@Seluj78](https://github.com/Seluj78) ([`3b6903d`](https://github.com/agent-of-empires/agent-of-empires/commit/3b6903d3ca7edb96d9e04254f0ac727340d82a17))
- **cli:** Add aoe session move to transfer sessions between profiles in [#4908](https://github.com/agent-of-empires/agent-of-empires/pull/4908) by [@Seluj78](https://github.com/Seluj78) ([`3bf2649`](https://github.com/agent-of-empires/agent-of-empires/commit/3bf26499e52559ba6b00d32c32ccbd3853db5055))
- **daemon:** Tag group-not-empty rejection with an error code in [#4937](https://github.com/agent-of-empires/agent-of-empires/pull/4937) by [@Seluj78](https://github.com/Seluj78) ([`cd48327`](https://github.com/agent-of-empires/agent-of-empires/commit/cd483271b38821fd19b10a3ad60dead2d4fdf4d5))
- **tui:** Resize the stacked session list by dragging in [#4859](https://github.com/agent-of-empires/agent-of-empires/pull/4859) by [@a81x](https://github.com/a81x) ([`548c58b`](https://github.com/agent-of-empires/agent-of-empires/commit/548c58b253f95b063d4b9cc9a23c194e6083fde4))
- **acp:** Show AskUserQuestion option previews in the web card in [#4918](https://github.com/agent-of-empires/agent-of-empires/pull/4918) by [@Seluj78](https://github.com/Seluj78) ([`227d023`](https://github.com/agent-of-empires/agent-of-empires/commit/227d023a4cdc69ae97a463b436655de01e021fa0))
- **web:** Count up and name the Agent while a Structured view Session starts in [#4863](https://github.com/agent-of-empires/agent-of-empires/pull/4863) by [@klubrake](https://github.com/klubrake) ([`2a5db1a`](https://github.com/agent-of-empires/agent-of-empires/commit/2a5db1a2bd789401ebdeccc667556ea73b5bbcbd))
- **web,server:** Themed group combobox in the new-session wizard in [#4864](https://github.com/agent-of-empires/agent-of-empires/pull/4864) by [@klubrake](https://github.com/klubrake) ([`61cf598`](https://github.com/agent-of-empires/agent-of-empires/commit/61cf5984466c7ee8498e084ad14b15468ee427ee))
- **web:** Say how to update in the update banner, per install method in [#4836](https://github.com/agent-of-empires/agent-of-empires/pull/4836) by [@klubrake](https://github.com/klubrake) ([`10c7b20`](https://github.com/agent-of-empires/agent-of-empires/commit/10c7b20e6d289bcc44774310b5b8c151b7188c99))
- **web:** Replace the tour's Settings steps with first-visit Settings intros in [#4860](https://github.com/agent-of-empires/agent-of-empires/pull/4860) by [@klubrake](https://github.com/klubrake) ([`19d1471`](https://github.com/agent-of-empires/agent-of-empires/commit/19d1471878dcf1b8b4958564e0a2865ceb05d57d))
- **serve:** Push session status changes to the dashboard over a websocket in [#4776](https://github.com/agent-of-empires/agent-of-empires/pull/4776) by [@Seluj78](https://github.com/Seluj78) ([`57445ff`](https://github.com/agent-of-empires/agent-of-empires/commit/57445ff072b83c4872ab2c5b4673eda66ba9cce9))
- **daemon:** Align native transport security and safe API errors in [#4743](https://github.com/agent-of-empires/agent-of-empires/pull/4743) by [@Seluj78](https://github.com/Seluj78) ([`b264770`](https://github.com/agent-of-empires/agent-of-empires/commit/b264770c3d5143909d7367c819fd69c3e3d347e5))
- **web:** Deep-link to a single setting from the Settings URL in [#4934](https://github.com/agent-of-empires/agent-of-empires/pull/4934) by [@Seluj78](https://github.com/Seluj78) ([`f418f40`](https://github.com/agent-of-empires/agent-of-empires/commit/f418f40c3aa897627e0c78fdce53c5f6aea7e029))
- **session:** Offer restart to apply an updated agent binary in [#4750](https://github.com/agent-of-empires/agent-of-empires/pull/4750) by [@Seluj78](https://github.com/Seluj78) ([`a4de0d2`](https://github.com/agent-of-empires/agent-of-empires/commit/a4de0d265a044eaf3603d05e96d7c5ee773bcdba))
- **cli:** Route aoe send through the daemon in [#4827](https://github.com/agent-of-empires/agent-of-empires/pull/4827) by [@Seluj78](https://github.com/Seluj78) ([`0af94d9`](https://github.com/agent-of-empires/agent-of-empires/commit/0af94d9f2d4dbf102cb6857bc4221a3b5e0655de))
- **sound:** Finer controls per target (events, browser scope, volume) in [#4924](https://github.com/agent-of-empires/agent-of-empires/pull/4924) by [@Seluj78](https://github.com/Seluj78) ([`70cf42a`](https://github.com/agent-of-empires/agent-of-empires/commit/70cf42a2e8062cc9ee90804fa862ee7f207fac8b))
- **server:** Expose sandbox image update status and pull to the dashboard in [#4868](https://github.com/agent-of-empires/agent-of-empires/pull/4868) by [@klubrake](https://github.com/klubrake) ([`b85aed5`](https://github.com/agent-of-empires/agent-of-empires/commit/b85aed59edc28cd585ad7e9abc86682572cdae15))
- **session:** Add per-session host-hook-only env via aoe add --hook-env in [#4830](https://github.com/agent-of-empires/agent-of-empires/pull/4830) by [@Seluj78](https://github.com/Seluj78) ([`7527a84`](https://github.com/agent-of-empires/agent-of-empires/commit/7527a84156c0cac6ab827820df66c340003a385c))
- **config:** Collapse structured-view settings into acp.structured_view in [#4828](https://github.com/agent-of-empires/agent-of-empires/pull/4828) by [@Seluj78](https://github.com/Seluj78) ([`9c8990a`](https://github.com/agent-of-empires/agent-of-empires/commit/9c8990aeb475127a9a19f0213f1ae87f4aa09291))
- **mcp:** Add aoe mcp config and the MCP control guide in [#4772](https://github.com/agent-of-empires/agent-of-empires/pull/4772) by [@WeAreResilience](https://github.com/WeAreResilience) ([`4745abc`](https://github.com/agent-of-empires/agent-of-empires/commit/4745abc5b719724dd980bc59cd1ec3c289590f38))
- **tui:** Open Connections from R and show one runtime state in the footer in [#4972](https://github.com/agent-of-empires/agent-of-empires/pull/4972) by [@klubrake](https://github.com/klubrake) ([`912fd8f`](https://github.com/agent-of-empires/agent-of-empires/commit/912fd8fc8617a2b2235f6854977bf960d7097106))
- **web:** Keyboard model for sidebar group headers and rows in [#4958](https://github.com/agent-of-empires/agent-of-empires/pull/4958) by [@klubrake](https://github.com/klubrake) ([`9448968`](https://github.com/agent-of-empires/agent-of-empires/commit/944896844308790dad76816362ceeda4857fb997))
- **daemon:** Converge the CLI read onto api.sock with a typed Principal in [#4994](https://github.com/agent-of-empires/agent-of-empires/pull/4994) by [@Seluj78](https://github.com/Seluj78) ([`a5ac502`](https://github.com/agent-of-empires/agent-of-empires/commit/a5ac502618328bf18ee06389b4d019e74d53dcfa))
- **session:** Set host-hook-only env from the web create flow in [#5025](https://github.com/agent-of-empires/agent-of-empires/pull/5025) by [@Seluj78](https://github.com/Seluj78) ([`24ea563`](https://github.com/agent-of-empires/agent-of-empires/commit/24ea563df24ae0845262142914000ae6298c7ec8))
- **web:** Add scrollbar beside full-screen mouse apps in [#5018](https://github.com/agent-of-empires/agent-of-empires/pull/5018) by [@Seluj78](https://github.com/Seluj78) ([`a02ef83`](https://github.com/agent-of-empires/agent-of-empires/commit/a02ef83423cc1339e2123ffec6417c36de8b09d5))
- **web:** Add copy buttons across the structured view in [#4751](https://github.com/agent-of-empires/agent-of-empires/pull/4751) by [@cwrau](https://github.com/cwrau) ([`a64a37e`](https://github.com/agent-of-empires/agent-of-empires/commit/a64a37e21d77d6ab687d56ca86084abfdb262d13))
- **sandbox:** Place Docker and Podman containers in the session's systemd slice in [#4780](https://github.com/agent-of-empires/agent-of-empires/pull/4780) by [@cwrau](https://github.com/cwrau) ([`7d8ac80`](https://github.com/agent-of-empires/agent-of-empires/commit/7d8ac806bb69a9a915b50ff459b72861920ccd7a))
- **worktree:** Expand env vars and ~ in path templates in [#4659](https://github.com/agent-of-empires/agent-of-empires/pull/4659) by [@cwrau](https://github.com/cwrau) ([`1321b18`](https://github.com/agent-of-empires/agent-of-empires/commit/1321b1868a885f85b985b8f75c8417aa7f6ed417))
- **server,web:** Recreate a sandboxed session's container from the web dashboard in [#5014](https://github.com/agent-of-empires/agent-of-empires/pull/5014) by [@klubrake](https://github.com/klubrake) ([`8f413e3`](https://github.com/agent-of-empires/agent-of-empires/commit/8f413e395e685f6d08649e2a1256194cf0a8bcdd))
- **daemon:** Add bulk session empty-trash endpoint and route the CLI through it in [#5027](https://github.com/agent-of-empires/agent-of-empires/pull/5027) by [@Seluj78](https://github.com/Seluj78) ([`2c7e407`](https://github.com/agent-of-empires/agent-of-empires/commit/2c7e407f484485de47231f24a81fb0cd65351551))
- **web:** Offer sandbox image updates in a dashboard banner in [#4949](https://github.com/agent-of-empires/agent-of-empires/pull/4949) by [@klubrake](https://github.com/klubrake) ([`a24aaa5`](https://github.com/agent-of-empires/agent-of-empires/commit/a24aaa57fb104d4944561604b2c9ecb5ca6289c8))
- **web:** Lead the usage-limit notice with the Agent, reset countdown and installed alternatives in [#4865](https://github.com/agent-of-empires/agent-of-empires/pull/4865) by [@klubrake](https://github.com/klubrake) ([`d533d7c`](https://github.com/agent-of-empires/agent-of-empires/commit/d533d7cfd8f6d84c3b31114959e550efed7adc82))
- **tui:** Set host-hook-only env from the new-session dialog in [#5077](https://github.com/agent-of-empires/agent-of-empires/pull/5077) by [@Seluj78](https://github.com/Seluj78) ([`e40ad5c`](https://github.com/agent-of-empires/agent-of-empires/commit/e40ad5c32448ab165f66fe3312de44110d93e361))
- **web:** Explain sidebar marks with a legend and accessible tooltips in [#5003](https://github.com/agent-of-empires/agent-of-empires/pull/5003) by [@klubrake](https://github.com/klubrake) ([`bf9aa0a`](https://github.com/agent-of-empires/agent-of-empires/commit/bf9aa0a2afdf8954230ba3fbe76adc58ea4aad54))
- **web:** Show the adapter compatibility error as steps that follow its state in [#4950](https://github.com/agent-of-empires/agent-of-empires/pull/4950) by [@klubrake](https://github.com/klubrake) ([`a4cabf5`](https://github.com/agent-of-empires/agent-of-empires/commit/a4cabf5a31cf2600a91a39764e05c2d3e8a3fb91))
- **cli:** Offer to restart the daemon when a new binary needs a migration in [#5067](https://github.com/agent-of-empires/agent-of-empires/pull/5067) by [@Seluj78](https://github.com/Seluj78) ([`13daba5`](https://github.com/agent-of-empires/agent-of-empires/commit/13daba5bb3e390db89a49da02143a8a2f0edbe52))
- **web:** Say why the queued strip is waiting and offer the action that ends it in [#5045](https://github.com/agent-of-empires/agent-of-empires/pull/5045) by [@klubrake](https://github.com/klubrake) ([`b600a4a`](https://github.com/agent-of-empires/agent-of-empires/commit/b600a4a7e17cd31e0cc9c96051595985cd1bd87d))
- **tui:** Show plugin-provided row status in [#4789](https://github.com/agent-of-empires/agent-of-empires/pull/4789) by [@athal7](https://github.com/athal7) ([`2a2e1a4`](https://github.com/agent-of-empires/agent-of-empires/commit/2a2e1a4201e940b6bc2126b9dc499041b7bab51b))
- **acp:** Show every Claude Workflow agent in the Sub agents pane in [#5092](https://github.com/agent-of-empires/agent-of-empires/pull/5092) by [@Seluj78](https://github.com/Seluj78) ([`6969757`](https://github.com/agent-of-empires/agent-of-empires/commit/6969757f345eea725736f66a90b337db5f0ef2ef))
- **web:** Read the ExitPlanMode plan in a modal from the approval card in [#5094](https://github.com/agent-of-empires/agent-of-empires/pull/5094) by [@Seluj78](https://github.com/Seluj78) ([`ec7bd0f`](https://github.com/agent-of-empires/agent-of-empires/commit/ec7bd0f8cab83c76140de76211679649b4499363))
- **web:** Group the Session menu by how often and how risky each action is in [#5126](https://github.com/agent-of-empires/agent-of-empires/pull/5126) by [@klubrake](https://github.com/klubrake) ([`8bd7207`](https://github.com/agent-of-empires/agent-of-empires/commit/8bd72072c8d1dcaebe3ed670d77395e70be655ad))
- **web:** Choose Structured view or Terminal view in the wizard's View row in [#4840](https://github.com/agent-of-empires/agent-of-empires/pull/4840) by [@klubrake](https://github.com/klubrake) ([`9ffbbf2`](https://github.com/agent-of-empires/agent-of-empires/commit/9ffbbf24be690929ea6a61d02fc4cbdefc1db924))
- **web:** Focus mode in [#5064](https://github.com/agent-of-empires/agent-of-empires/pull/5064) by [@mathias-kende](https://github.com/mathias-kende) ([`bc3c5b4`](https://github.com/agent-of-empires/agent-of-empires/commit/bc3c5b4438d49d312d72b76579ce9a939159c55e))
- **plugin:** Add agent launch and discovery in [#4782](https://github.com/agent-of-empires/agent-of-empires/pull/4782) by [@athal7](https://github.com/athal7) ([`655ab73`](https://github.com/agent-of-empires/agent-of-empires/commit/655ab7316560b7c4b118196d9506993122a1cfb7))
- **cli:** Route config commands through the Daemon in [#4834](https://github.com/agent-of-empires/agent-of-empires/pull/4834) by [@Seluj78](https://github.com/Seluj78) ([`09f81cd`](https://github.com/agent-of-empires/agent-of-empires/commit/09f81cd5e6200469564e5fa440bdc280befad394))
- **server:** Forward typed, credential-free create failure codes in [#4976](https://github.com/agent-of-empires/agent-of-empires/pull/4976) by [@klubrake](https://github.com/klubrake) ([`4d4f126`](https://github.com/agent-of-empires/agent-of-empires/commit/4d4f12693edb409e032cef3375749ed3b25c7aba))
- **acp:** Show Claude 5 summarized thinking in structured view in [#5242](https://github.com/agent-of-empires/agent-of-empires/pull/5242) by [@Seluj78](https://github.com/Seluj78) ([`15868f9`](https://github.com/agent-of-empires/agent-of-empires/commit/15868f950016bc8c5b07e5b59daeaca33a68ec18))
- **plugin:** Add native status and explicit replies in [#4783](https://github.com/agent-of-empires/agent-of-empires/pull/4783) by [@athal7](https://github.com/athal7) ([`b1e7d28`](https://github.com/agent-of-empires/agent-of-empires/commit/b1e7d28b685694dd57dd46ae5729014f5046bcfd))
- **web:** Open the Agent's sign-in steps from the Not logged in label in [#5099](https://github.com/agent-of-empires/agent-of-empires/pull/5099) by [@klubrake](https://github.com/klubrake) ([`18c75b2`](https://github.com/agent-of-empires/agent-of-empires/commit/18c75b2e3561432ea859facd86d7c7aa05b5ef2a))
- **web:** Show a failed create in the wizard with one way forward in [#5000](https://github.com/agent-of-empires/agent-of-empires/pull/5000) by [@klubrake](https://github.com/klubrake) ([`4dc23e0`](https://github.com/agent-of-empires/agent-of-empires/commit/4dc23e0868453fc2fc6fbf869e0171b2d87dbbb4))



### New Contributors

- [@mathias-kende](https://github.com/mathias-kende) made their first contribution in [#5064](https://github.com/agent-of-empires/agent-of-empires/pull/5064)
- [@ness001](https://github.com/ness001) made their first contribution in [#5060](https://github.com/agent-of-empires/agent-of-empires/pull/5060)
- [@Ken-Jee](https://github.com/Ken-Jee) made their first contribution in [#4872](https://github.com/agent-of-empires/agent-of-empires/pull/4872)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.21.0...v1.22.0
## [1.21.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.21.0) - 2026-10-21



### Bug Fixes

- **session:** Keep a concurrently written transcript when the carry replaces in [#4518](https://github.com/agent-of-empires/agent-of-empires/pull/4518) by [@Seluj78](https://github.com/Seluj78) ([`db39b52`](https://github.com/agent-of-empires/agent-of-empires/commit/db39b52c8a4d8092b2e586b592d568970a3c69a2))
- **web:** Recover the live terminal in place after the agent exits in [#4513](https://github.com/agent-of-empires/agent-of-empires/pull/4513) by [@Seluj78](https://github.com/Seluj78) ([`b39eaf6`](https://github.com/agent-of-empires/agent-of-empires/commit/b39eaf6aebe9753acdc6c687ef7f511f8e931868))
- **settings:** Keep accepted edits across remounts and serialise profile writes in [#4525](https://github.com/agent-of-empires/agent-of-empires/pull/4525) by [@Seluj78](https://github.com/Seluj78) ([`18d70b8`](https://github.com/agent-of-empires/agent-of-empires/commit/18d70b844f0edb05be58656607d616bc210d42d0))
- **daemon:** Bound systemd notification writes in [#4458](https://github.com/agent-of-empires/agent-of-empires/pull/4458) by [@jerome-benoit](https://github.com/jerome-benoit) ([`7138448`](https://github.com/agent-of-empires/agent-of-empires/commit/7138448f680911d977d3c1bb79a42e87a231c050))
- **web:** Name only the recovery actions that render on the sandboxed startup error in [#4599](https://github.com/agent-of-empires/agent-of-empires/pull/4599) by [@klubrake](https://github.com/klubrake) ([`15af8d6`](https://github.com/agent-of-empires/agent-of-empires/commit/15af8d6e278e5894a52068659a2ac8975d8d752b))
- **acp:** Resolve MCP header env references in [#4568](https://github.com/agent-of-empires/agent-of-empires/pull/4568) by [@athal7](https://github.com/athal7) ([`1ee264f`](https://github.com/agent-of-empires/agent-of-empires/commit/1ee264f7f910e38651de828fab2fa9c44d51bad0))
- **web:** Don't re-queue confirmed prompts the server already drained in [#4602](https://github.com/agent-of-empires/agent-of-empires/pull/4602) by [@cwrau](https://github.com/cwrau) ([`9519ecc`](https://github.com/agent-of-empires/agent-of-empires/commit/9519ecc936b651c84a146030f569f5adce038c43))
- **web:** Type dashboard setting names by the server schema in [#4516](https://github.com/agent-of-empires/agent-of-empires/pull/4516) by [@Seluj78](https://github.com/Seluj78) ([`655a09b`](https://github.com/agent-of-empires/agent-of-empires/commit/655a09b6d61723f16aeb96d66bc10412988868b2))
- **web:** Fold subagent children into their parent across message splits in [#4606](https://github.com/agent-of-empires/agent-of-empires/pull/4606) by [@Seluj78](https://github.com/Seluj78) ([`6be47a6`](https://github.com/agent-of-empires/agent-of-empires/commit/6be47a6548db642b14429a8034d30dd7232dc025))
- **plugin:** Prune worker logs and name them by plugin id in [#4619](https://github.com/agent-of-empires/agent-of-empires/pull/4619) by [@cwrau](https://github.com/cwrau) ([`d360825`](https://github.com/agent-of-empires/agent-of-empires/commit/d360825505628028de1691698b583937d1f5d5ea))
- **server:** Flag a working directory that isn't a repository on the diff and session payloads in [#4621](https://github.com/agent-of-empires/agent-of-empires/pull/4621) by [@klubrake](https://github.com/klubrake) ([`1220f8d`](https://github.com/agent-of-empires/agent-of-empires/commit/1220f8dbaa35bb96fe1826e554166b374a4e7e0b))
- **serve:** Exempt plugin page document routes from the login redirect in [#4615](https://github.com/agent-of-empires/agent-of-empires/pull/4615) by [@Seluj78](https://github.com/Seluj78) ([`58cc674`](https://github.com/agent-of-empires/agent-of-empires/commit/58cc674d12213e2d533ab1d439bcbe45b9969f82))
- **tui:** Default subgroup deletion to moving sessions to parent in [#4561](https://github.com/agent-of-empires/agent-of-empires/pull/4561) by [@Eric162](https://github.com/Eric162) ([`5f955a4`](https://github.com/agent-of-empires/agent-of-empires/commit/5f955a4f9ba0c8553a4ea406b6cdd7d60885a2e9))
- **plugin:** Send unread in sessions.list rows in [#4628](https://github.com/agent-of-empires/agent-of-empires/pull/4628) by [@Seluj78](https://github.com/Seluj78) ([`2abaed2`](https://github.com/agent-of-empires/agent-of-empires/commit/2abaed2c04be9b3d9bc66a3114d6a39ff688ff9c))
- **web:** Confirm before disabling the web dashboard plugin in [#4626](https://github.com/agent-of-empires/agent-of-empires/pull/4626) by [@klubrake](https://github.com/klubrake) ([`adac1eb`](https://github.com/agent-of-empires/agent-of-empires/commit/adac1eb1ae7f911ae5a33c0cd878a81335e3ce87))
- **web:** Keep the clear tombstone after quota cleanup frees the bytes in [#4622](https://github.com/agent-of-empires/agent-of-empires/pull/4622) by [@Seluj78](https://github.com/Seluj78) ([`787c60d`](https://github.com/agent-of-empires/agent-of-empires/commit/787c60d2d8290618949e7675f858d6a48444749f))
- **worktree:** Relock the source when the submodule inventory fails in [#4652](https://github.com/agent-of-empires/agent-of-empires/pull/4652) by [@Seluj78](https://github.com/Seluj78) ([`64afb38`](https://github.com/agent-of-empires/agent-of-empires/commit/64afb389f391e7c3555d11b702b6a0f93296b3f8))
- **tui:** Distinguish same-named groups across profiles in [#4624](https://github.com/agent-of-empires/agent-of-empires/pull/4624) by [@Seluj78](https://github.com/Seluj78) ([`cf976a7`](https://github.com/agent-of-empires/agent-of-empires/commit/cf976a76c70afb7bd534616146ac2db7321692f2))
- **web:** Keep push actions owned through settlement in [#4612](https://github.com/agent-of-empires/agent-of-empires/pull/4612) by [@Seluj78](https://github.com/Seluj78) ([`d0d4466`](https://github.com/agent-of-empires/agent-of-empires/commit/d0d4466c5c12f4d36de65fde699db901199c24a6))
- **web:** Keep useFileContents byte-budget test off huge diffs in [#4657](https://github.com/agent-of-empires/agent-of-empires/pull/4657) by [@Seluj78](https://github.com/Seluj78) ([`721d9e2`](https://github.com/agent-of-empires/agent-of-empires/commit/721d9e233e2ddaedf008f6d25f5c93e828b405a1))
- **serve:** Keep status probes from deleting a replacement daemon's state in [#4629](https://github.com/agent-of-empires/agent-of-empires/pull/4629) by [@Seluj78](https://github.com/Seluj78) ([`91c1a55`](https://github.com/agent-of-empires/agent-of-empires/commit/91c1a556bc17c722a482733e145c8f1fbced78e7))
- **web:** Show tool result media under its card in [#4665](https://github.com/agent-of-empires/agent-of-empires/pull/4665) by [@cwrau](https://github.com/cwrau) ([`a5ced19`](https://github.com/agent-of-empires/agent-of-empires/commit/a5ced1987c9dc6fc050d2bdc3cbd4e5d0dc89be4))
- **session:** Run one-shot agents standalone in a scope in [#4677](https://github.com/agent-of-empires/agent-of-empires/pull/4677) by [@cwrau](https://github.com/cwrau) ([`13f7f6f`](https://github.com/agent-of-empires/agent-of-empires/commit/13f7f6f2e73e0d7ff7ad61a7977127c006998bb8))
- **web:** Show attachments in one bubble and expand images in a lightbox in [#4674](https://github.com/agent-of-empires/agent-of-empires/pull/4674) by [@cwrau](https://github.com/cwrau) ([`702f587`](https://github.com/agent-of-empires/agent-of-empires/commit/702f5878e4d95145d4476fe9c3bcdc572ab4f200))
- **web:** Show Read file content from the session when the adapter sends none in [#4678](https://github.com/agent-of-empires/agent-of-empires/pull/4678) by [@cwrau](https://github.com/cwrau) ([`fb6c3e5`](https://github.com/agent-of-empires/agent-of-empires/commit/fb6c3e50e00de58e34024080aabb0818626a29d2))
- **client:** Authenticate session-list requests with passphrase sessions in [#4661](https://github.com/agent-of-empires/agent-of-empires/pull/4661) by [@Seluj78](https://github.com/Seluj78) ([`887f4f9`](https://github.com/agent-of-empires/agent-of-empires/commit/887f4f9ef7b2dc1a9c2a948e88b6785282908b63))
- **web:** Keep settings open when dismissing dialogs in [#4669](https://github.com/agent-of-empires/agent-of-empires/pull/4669) by [@snowyukitty](https://github.com/snowyukitty) ([`79a1165`](https://github.com/agent-of-empires/agent-of-empires/commit/79a1165d9082395b58f358382374cdf3d6863642))
- **web:** Neutral diff state and no Diff auto-open for non-git sessions in [#4644](https://github.com/agent-of-empires/agent-of-empires/pull/4644) by [@klubrake](https://github.com/klubrake) ([`3e4b66d`](https://github.com/agent-of-empires/agent-of-empires/commit/3e4b66d179d72eb9c6bf0f5753229b922a1460dc))
- **web:** Keep the terminal grid clear of the pane focus frame in [#4620](https://github.com/agent-of-empires/agent-of-empires/pull/4620) by [@klubrake](https://github.com/klubrake) ([`35a9856`](https://github.com/agent-of-empires/agent-of-empires/commit/35a98561aec9977d9fe946c1d67dcea476af4898))
- **tui:** Report every system opener failure from one poll in [#4668](https://github.com/agent-of-empires/agent-of-empires/pull/4668) by [@jipeng6036-del](https://github.com/jipeng6036-del) ([`32c3df8`](https://github.com/agent-of-empires/agent-of-empires/commit/32c3df88cba3eab9e3ab2be7c3a019fd9a77e792))
- **web:** Show inclusive end line in read card range header in [#4684](https://github.com/agent-of-empires/agent-of-empires/pull/4684) by [@Seluj78](https://github.com/Seluj78) ([`0feaea1`](https://github.com/agent-of-empires/agent-of-empires/commit/0feaea15a4343734b78d6c0994b8f9e6644f907a))
- **tui:** Apply a queued serve probe result before requesting the next one in [#4688](https://github.com/agent-of-empires/agent-of-empires/pull/4688) by [@Seluj78](https://github.com/Seluj78) ([`d533007`](https://github.com/agent-of-empires/agent-of-empires/commit/d533007f7670438c6a540df6bdecb0dfe94bfdf7))
- **tmux:** Keep Claude sessions running while a monitor is armed in [#4691](https://github.com/agent-of-empires/agent-of-empires/pull/4691) by [@Seluj78](https://github.com/Seluj78) ([`d4af04d`](https://github.com/agent-of-empires/agent-of-empires/commit/d4af04dd7cfcaf80797b3cc27b13b4bb118b0d57))
- **web:** Wait for shortcut listener before pressing keys in mocked specs in [#4695](https://github.com/agent-of-empires/agent-of-empires/pull/4695) by [@Seluj78](https://github.com/Seluj78) ([`d538b74`](https://github.com/agent-of-empires/agent-of-empires/commit/d538b745d66f359a609570657d93f3b333a330a5))
- **acp:** Report a missing adapter before launching the runner in [#4654](https://github.com/agent-of-empires/agent-of-empires/pull/4654) by [@klubrake](https://github.com/klubrake) ([`5729922`](https://github.com/agent-of-empires/agent-of-empires/commit/57299229c16af544b7968673dc5d8f7fd77f45bd))
- **web:** Correct first-run welcome and tour copy in [#4641](https://github.com/agent-of-empires/agent-of-empires/pull/4641) by [@klubrake](https://github.com/klubrake) ([`df298a9`](https://github.com/agent-of-empires/agent-of-empires/commit/df298a9d2fbc6a7028d1a797e8566ff7c7841fd5))
- **web:** Preserve transcript pinning through folds in [#4586](https://github.com/agent-of-empires/agent-of-empires/pull/4586) by [@athal7](https://github.com/athal7) ([`880fb20`](https://github.com/agent-of-empires/agent-of-empires/commit/880fb20ba84c0bb9d0dd58ecc9811cc0fc411218))
- **agents:** Launch codex with --no-daemon so hooks see the pane's instance id in [#4630](https://github.com/agent-of-empires/agent-of-empires/pull/4630) by [@Seluj78](https://github.com/Seluj78) ([`f1f883e`](https://github.com/agent-of-empires/agent-of-empires/commit/f1f883ed82e39a6672d0ceb884f0d462def7a3f2))
- **session:** Probe the container for native files no mount projects in [#4700](https://github.com/agent-of-empires/agent-of-empires/pull/4700) by [@Seluj78](https://github.com/Seluj78) ([`a99ab81`](https://github.com/agent-of-empires/agent-of-empires/commit/a99ab818b15cefa58ceeeb42dbd55583d21933f7))
- **session:** Pin trust-file entry with O_PATH before opening on Linux in [#4713](https://github.com/agent-of-empires/agent-of-empires/pull/4713) by [@Seluj78](https://github.com/Seluj78) ([`1859c78`](https://github.com/agent-of-empires/agent-of-empires/commit/1859c7820e39248656613aa4a8b1edfbbf9b69b4))
- **session:** Name ChatGPT login in the managed Codex auth refusal in [#4701](https://github.com/agent-of-empires/agent-of-empires/pull/4701) by [@Seluj78](https://github.com/Seluj78) ([`c405bab`](https://github.com/agent-of-empires/agent-of-empires/commit/c405bab826194ec38b41e6535466d76b8dc2fb54))
- **omp:** Detect status across configurable layouts in [#4672](https://github.com/agent-of-empires/agent-of-empires/pull/4672) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3914d84`](https://github.com/agent-of-empires/agent-of-empires/commit/3914d84f4401125b088e5db74cbfbc4aa02f77a6))
- **web:** Ask which sibling a shared-worktree row action targets in [#4694](https://github.com/agent-of-empires/agent-of-empires/pull/4694) by [@Seluj78](https://github.com/Seluj78) ([`de77a36`](https://github.com/agent-of-empires/agent-of-empires/commit/de77a36387122b9138596ecafc3cb43f941e26c7))
- **web:** Reload cached structured-view state mid-turn through the cold open in [#4623](https://github.com/agent-of-empires/agent-of-empires/pull/4623) by [@Seluj78](https://github.com/Seluj78) ([`2ba93cd`](https://github.com/agent-of-empires/agent-of-empires/commit/2ba93cd0c4768a3edc17eccd0fbb4acc41b3e9c0))
- **ci:** Route unowned paths to maintainers via CODEOWNERS catch-all in [#4738](https://github.com/agent-of-empires/agent-of-empires/pull/4738) by [@Seluj78](https://github.com/Seluj78) ([`877e059`](https://github.com/agent-of-empires/agent-of-empires/commit/877e059808e61bd2786fee1b31c09825de472f17))
- **web:** Load repository owner avatars only for GitHub remotes in [#4725](https://github.com/agent-of-empires/agent-of-empires/pull/4725) by [@klubrake](https://github.com/klubrake) ([`834ea10`](https://github.com/agent-of-empires/agent-of-empires/commit/834ea103a9f0f485b503de27b83e9948d807a4b5))
- **daemon:** Derive JsonSchema on worker start and resume reason wire types by [@Seluj78](https://github.com/Seluj78) ([`4e6a677`](https://github.com/agent-of-empires/agent-of-empires/commit/4e6a67714f798b53dca24d7880d1da6a5a041213))
- **serve:** Run daemon lifecycle controls before startup migrations in [#4732](https://github.com/agent-of-empires/agent-of-empires/pull/4732) by [@Seluj78](https://github.com/Seluj78) ([`ed62428`](https://github.com/agent-of-empires/agent-of-empires/commit/ed62428b063f5b2668dcbda5cff3ea39d74cb67b))
- **acp:** Resolve claude-code alias when looking up acp defaults in [#4729](https://github.com/agent-of-empires/agent-of-empires/pull/4729) by [@Seluj78](https://github.com/Seluj78) ([`8772f5d`](https://github.com/agent-of-empires/agent-of-empires/commit/8772f5d128edba78bedcca9645ae4bd48055c40e))
- **server:** Bound profile alias filesystem scans in [#4746](https://github.com/agent-of-empires/agent-of-empires/pull/4746) by [@Seluj78](https://github.com/Seluj78) ([`cd086ee`](https://github.com/agent-of-empires/agent-of-empires/commit/cd086eed31bd186fbd065bc764ce48abe8789f84))
- **acp:** Park a prompted turn that ends on a rejected rate-limit window in [#4730](https://github.com/agent-of-empires/agent-of-empires/pull/4730) by [@Seluj78](https://github.com/Seluj78) ([`3308630`](https://github.com/agent-of-empires/agent-of-empires/commit/3308630cb8dc371ecf8d4079bfad058617002aa5))
- **acp:** Announce context reset when a new conversation replaces the old one in [#4742](https://github.com/agent-of-empires/agent-of-empires/pull/4742) by [@Seluj78](https://github.com/Seluj78) ([`f186c41`](https://github.com/agent-of-empires/agent-of-empires/commit/f186c41e20f2eac113efd03b9a46c1f0f63384b4))
- **daemon:** Retain runtime rows when profile enumeration fails in [#4741](https://github.com/agent-of-empires/agent-of-empires/pull/4741) by [@pujitha24](https://github.com/pujitha24) ([`e869dfd`](https://github.com/agent-of-empires/agent-of-empires/commit/e869dfded384ead4c999bb0797de47b555feb3fb))
- **server:** Hide the web update banner while the Homebrew formula lags in [#4757](https://github.com/agent-of-empires/agent-of-empires/pull/4757) by [@klubrake](https://github.com/klubrake) ([`652c998`](https://github.com/agent-of-empires/agent-of-empires/commit/652c998d5321b0bf62b7f119c08c27a9949aea1a))
- **process:** Treat a mid-exit process as in no group during the runner census in [#4770](https://github.com/agent-of-empires/agent-of-empires/pull/4770) by [@Seluj78](https://github.com/Seluj78) ([`c2297c0`](https://github.com/agent-of-empires/agent-of-empires/commit/c2297c0d6bbb9e636b44a5bd544af391d9455289))
- **web:** Show one connection or update banner at a time in [#4763](https://github.com/agent-of-empires/agent-of-empires/pull/4763) by [@klubrake](https://github.com/klubrake) ([`9ad73a4`](https://github.com/agent-of-empires/agent-of-empires/commit/9ad73a4c691fbde71a3b0adf368dfd53646f3bfc))
- **acp:** Say why a bundled adapter was refused instead of "not found" in [#4753](https://github.com/agent-of-empires/agent-of-empires/pull/4753) by [@klubrake](https://github.com/klubrake) ([`4cdb0fe`](https://github.com/agent-of-empires/agent-of-empires/commit/4cdb0fea3042f25aa3881d182d78e1c03b0d335f))
- **deps:** Use platform roots for websocket TLS in [#4787](https://github.com/agent-of-empires/agent-of-empires/pull/4787) by [@athal7](https://github.com/athal7) ([`d1b2f17`](https://github.com/agent-of-empires/agent-of-empires/commit/d1b2f17cdf33e5b747d3b3ffcbc148c143d20279))


### Features

- **tui:** Surface the paired terminal in Agent view, live mode and a split preview in [#4536](https://github.com/agent-of-empires/agent-of-empires/pull/4536) by [@Seluj78](https://github.com/Seluj78) ([`b738434`](https://github.com/agent-of-empires/agent-of-empires/commit/b738434bb8eca62e7c6a1a9e5cf8779f33d11573))
- **web:** Bridge session.archive and session.trash gated by session.write in [#4564](https://github.com/agent-of-empires/agent-of-empires/pull/4564) by [@Seluj78](https://github.com/Seluj78) ([`011f34d`](https://github.com/agent-of-empires/agent-of-empires/commit/011f34d0fa4cda8eb1b2c9cc054f38e5a8e47be1))
- **tui:** Show the web dashboard on the shortcut bar in [#4538](https://github.com/agent-of-empires/agent-of-empires/pull/4538) by [@klubrake](https://github.com/klubrake) ([`c9ea55e`](https://github.com/agent-of-empires/agent-of-empires/commit/c9ea55e3d5423c395cfb710e8ddeff0b207ed1cd))
- **tui:** Let a setting allow non-web preview link targets in [#4560](https://github.com/agent-of-empires/agent-of-empires/pull/4560) by [@djskinner](https://github.com/djskinner) ([`7ec0f49`](https://github.com/agent-of-empires/agent-of-empires/commit/7ec0f4933d04c10353b7354b173cfe4c10e4352d))
- **web:** Navigate the session list with arrow keys in [#4631](https://github.com/agent-of-empires/agent-of-empires/pull/4631) by [@athal7](https://github.com/athal7) ([`bc75fda`](https://github.com/agent-of-empires/agent-of-empires/commit/bc75fda95504f96a934cb51ce275234f0ab5bd59))
- **cli:** Add aoe ps watch and session details in [#4639](https://github.com/agent-of-empires/agent-of-empires/pull/4639) by [@Seluj78](https://github.com/Seluj78) ([`1094e63`](https://github.com/agent-of-empires/agent-of-empires/commit/1094e63db1c7b0558b5fd151b01313c3a858959e))
- **cli:** Refuse aoe migrate while a daemon runs in [#4616](https://github.com/agent-of-empires/agent-of-empires/pull/4616) by [@Seluj78](https://github.com/Seluj78) ([`e9e2d7b`](https://github.com/agent-of-empires/agent-of-empires/commit/e9e2d7bc8b2ab5556aacd21f5cee240025fe52c3))
- **web:** Add plugin page buttons, split view and session menu in [#4611](https://github.com/agent-of-empires/agent-of-empires/pull/4611) by [@Seluj78](https://github.com/Seluj78) ([`f355355`](https://github.com/agent-of-empires/agent-of-empires/commit/f35535507c1c16cdf759d206b502ff7b1d07b54b))
- **session:** Fork prime-agent with a value-bearing --fork flag in [#4640](https://github.com/agent-of-empires/agent-of-empires/pull/4640) by [@Seluj78](https://github.com/Seluj78) ([`0457637`](https://github.com/agent-of-empires/agent-of-empires/commit/04576373db356832df633ac004c61ac71a6669cf))
- **plugin:** Per-project plugin settings via per_project manifest flag in [#4660](https://github.com/agent-of-empires/agent-of-empires/pull/4660) by [@cwrau](https://github.com/cwrau) ([`dd93170`](https://github.com/agent-of-empires/agent-of-empires/commit/dd9317004efa63d63b48bbfbb13ae61b17ce4b80))
- **web:** Render images inline and offer a download for other binary files in the file viewer in [#4675](https://github.com/agent-of-empires/agent-of-empires/pull/4675) by [@cwrau](https://github.com/cwrau) ([`7086f81`](https://github.com/agent-of-empires/agent-of-empires/commit/7086f811915af7df9005b952691bc377ba906aa2))
- **plugins:** Allow downloads from plugin pages in [#4658](https://github.com/agent-of-empires/agent-of-empires/pull/4658) by [@Seluj78](https://github.com/Seluj78) ([`3d7966a`](https://github.com/agent-of-empires/agent-of-empires/commit/3d7966aeeadddd9333d1d6862ac5750347c4e66f))
- **mcp:** Add, edit and delete AoE-owned MCP servers in [#4643](https://github.com/agent-of-empires/agent-of-empires/pull/4643) by [@Seluj78](https://github.com/Seluj78) ([`565cd82`](https://github.com/agent-of-empires/agent-of-empires/commit/565cd829e672bb4f3dcff40f61ec7d2f418de479))
- **daemon:** Generate the live-stream TypeScript types from Rust (ts-rs) in [#4649](https://github.com/agent-of-empires/agent-of-empires/pull/4649) by [@Seluj78](https://github.com/Seluj78) ([`7740281`](https://github.com/agent-of-empires/agent-of-empires/commit/77402819589109b6b7c839ce13cf7c6d33cce969))
- **plugins:** Feature agent-of-empires.kanban 1.0.0 in featured.toml in [#4692](https://github.com/agent-of-empires/agent-of-empires/pull/4692) by [@Seluj78](https://github.com/Seluj78) ([`a89883e`](https://github.com/agent-of-empires/agent-of-empires/commit/a89883edfce68f48f1db74f298021a22f0052fe7))
- **cli:** Read runtime state through the daemon in [#4136](https://github.com/agent-of-empires/agent-of-empires/pull/4136) by [@jerome-benoit](https://github.com/jerome-benoit) ([`0b1a5c7`](https://github.com/agent-of-empires/agent-of-empires/commit/0b1a5c7eff31c9d31eb9271e9cba80672ec5fe4b))
- **sandbox:** Sync Claude agents and commands dirs into sandboxes in [#4662](https://github.com/agent-of-empires/agent-of-empires/pull/4662) by [@Seluj78](https://github.com/Seluj78) ([`d9b0cd4`](https://github.com/agent-of-empires/agent-of-empires/commit/d9b0cd41bb9af8280af1ea81a85a7af9be8156db))
- **sandbox:** Add host_hooks.before_destroy run on the host at purge in [#4699](https://github.com/agent-of-empires/agent-of-empires/pull/4699) by [@Seluj78](https://github.com/Seluj78) ([`1ebe64f`](https://github.com/agent-of-empires/agent-of-empires/commit/1ebe64fd244a03016a4bd3bd2e05114de76c3033))
- **tui:** Sort the remote-home picker by plugin sort-key in [#4735](https://github.com/agent-of-empires/agent-of-empires/pull/4735) by [@Seluj78](https://github.com/Seluj78) ([`e06bb50`](https://github.com/agent-of-empires/agent-of-empires/commit/e06bb5043bbb90842c47399a92bfe8d4f9795c10))
- **acp:** Report whether a Worker is starting or resuming in [#4739](https://github.com/agent-of-empires/agent-of-empires/pull/4739) by [@Seluj78](https://github.com/Seluj78) ([`82d8c56`](https://github.com/agent-of-empires/agent-of-empires/commit/82d8c56ce611e589eec53154db48aca1f3de0c84))
- **mcp:** Daemon hosts /mcp with list_sessions and whoami in [#4680](https://github.com/agent-of-empires/agent-of-empires/pull/4680) by [@cwrau](https://github.com/cwrau) ([`b9d39c6`](https://github.com/agent-of-empires/agent-of-empires/commit/b9d39c690e4aaf62b1485a368251cdaf069e9f5b))
- **tui:** Pick another tunnel provider from the serve error screen in [#4714](https://github.com/agent-of-empires/agent-of-empires/pull/4714) by [@klubrake](https://github.com/klubrake) ([`a172752`](https://github.com/agent-of-empires/agent-of-empires/commit/a172752597e455fb29dfa6cb51e97e1b91ce7be4))
- **web:** Play status sounds in the browser in [#4650](https://github.com/agent-of-empires/agent-of-empires/pull/4650) by [@matthewpwatkins](https://github.com/matthewpwatkins) ([`0673933`](https://github.com/agent-of-empires/agent-of-empires/commit/0673933f24a233ff76263952a7b1c5d7126b0534))
- **cli:** Add aoe add --effort and aoe acp set-option in [#4737](https://github.com/agent-of-empires/agent-of-empires/pull/4737) by [@Seluj78](https://github.com/Seluj78) ([`9d9f9f6`](https://github.com/agent-of-empires/agent-of-empires/commit/9d9f9f67ea0e63c6fa94050e62b87d36c9f32ea0))
- **serve:** Sign in to the web dashboard with a passkey in [#4736](https://github.com/agent-of-empires/agent-of-empires/pull/4736) by [@Seluj78](https://github.com/Seluj78) ([`51ed4ba`](https://github.com/agent-of-empires/agent-of-empires/commit/51ed4ba0d2fcbc5e3d30dda98afbb94561044272))
- **worktree:** Pick an existing worktree in attach mode (web and TUI) in [#4744](https://github.com/agent-of-empires/agent-of-empires/pull/4744) by [@Seluj78](https://github.com/Seluj78) ([`f0c9a71`](https://github.com/agent-of-empires/agent-of-empires/commit/f0c9a71635e9d9edd2ab3e0dc8dec8f4ad0cd7d6))
- **acp:** Report how to install a session's adapter in [#4715](https://github.com/agent-of-empires/agent-of-empires/pull/4715) by [@klubrake](https://github.com/klubrake) ([`7905b74`](https://github.com/agent-of-empires/agent-of-empires/commit/7905b74b0d0145598509a1d67ba2748f403280c2))
- **web:** Add redacted Logs tab to Settings in [#4745](https://github.com/agent-of-empires/agent-of-empires/pull/4745) by [@Seluj78](https://github.com/Seluj78) ([`21312ad`](https://github.com/agent-of-empires/agent-of-empires/commit/21312ad1bd9b72707de6ac558b37de70172d5e68))


### Performance

- **tui:** Defer blocking startup work in [#4566](https://github.com/agent-of-empires/agent-of-empires/pull/4566) by [@Eric162](https://github.com/Eric162) ([`4b3c9a6`](https://github.com/agent-of-empires/agent-of-empires/commit/4b3c9a6b744f779a450d650ff5252bdd327b5374))
- **ci:** Fit each push into fewer runner slots in [#4795](https://github.com/agent-of-empires/agent-of-empires/pull/4795) by [@Seluj78](https://github.com/Seluj78) ([`98d4e33`](https://github.com/agent-of-empires/agent-of-empires/commit/98d4e3349522b90f55b8fe05ce62f4646ac446ec))



### New Contributors

- [@pujitha24](https://github.com/pujitha24) made their first contribution in [#4741](https://github.com/agent-of-empires/agent-of-empires/pull/4741)
- [@jipeng6036-del](https://github.com/jipeng6036-del) made their first contribution in [#4668](https://github.com/agent-of-empires/agent-of-empires/pull/4668)
- [@snowyukitty](https://github.com/snowyukitty) made their first contribution in [#4669](https://github.com/agent-of-empires/agent-of-empires/pull/4669)
- [@djskinner](https://github.com/djskinner) made their first contribution in [#4560](https://github.com/agent-of-empires/agent-of-empires/pull/4560)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.20.0...v1.21.0
## [1.20.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.20.0) - 2026-10-15



### Bug Fixes

- **cli:** Skip caller during restart all in [#4302](https://github.com/agent-of-empires/agent-of-empires/pull/4302) by [@mikemikimike](https://github.com/mikemikimike) ([`4cce1db`](https://github.com/agent-of-empires/agent-of-empires/commit/4cce1db45236556db9ad32eddd1381abb9e89652))
- **session:** Surface the agent's error when Auto-name now fails in [#4312](https://github.com/agent-of-empires/agent-of-empires/pull/4312) by [@Seluj78](https://github.com/Seluj78) ([`efc8edc`](https://github.com/agent-of-empires/agent-of-empires/commit/efc8edc5fa1e93275414c6f6f268a55cbb91e18e))
- **web:** Restore sidebar focus from session input in [#4317](https://github.com/agent-of-empires/agent-of-empires/pull/4317) by [@athal7](https://github.com/athal7) ([`873a15d`](https://github.com/agent-of-empires/agent-of-empires/commit/873a15d8b26271bf11af30069f9dc5d65dd7ba4c))
- **web:** Keep opened tool cards and scroll position when a run folds into a group in [#4301](https://github.com/agent-of-empires/agent-of-empires/pull/4301) by [@cwrau](https://github.com/cwrau) ([`49a7a38`](https://github.com/agent-of-empires/agent-of-empires/commit/49a7a38ea20bc7e3c00d0f274afe468b7666d51c))
- **tui:** Name the Space key in live-send chord labels in [#4326](https://github.com/agent-of-empires/agent-of-empires/pull/4326) by [@alonz](https://github.com/alonz) ([`fd56b26`](https://github.com/agent-of-empires/agent-of-empires/commit/fd56b2690729fb17fa30a819d6d0d330542143f9))
- **web:** Allow editing list entries and always show remove button in [#4306](https://github.com/agent-of-empires/agent-of-empires/pull/4306) by [@cwrau](https://github.com/cwrau) ([`9cc4f98`](https://github.com/agent-of-empires/agent-of-empires/commit/9cc4f989e92576c47ba8b8f4bf53ca4d9cfe81d4))
- **acp:** Refresh claude adapter for haiku 5.5 in [#4344](https://github.com/agent-of-empires/agent-of-empires/pull/4344) by [@NicoCastillo](https://github.com/NicoCastillo) ([`29e7293`](https://github.com/agent-of-empires/agent-of-empires/commit/29e7293b9f9f5c8a48d37c09f0da270808b49028))
- **web:** Keep transcript pinned while typing in the composer in [#4335](https://github.com/agent-of-empires/agent-of-empires/pull/4335) by [@cwrau](https://github.com/cwrau) ([`db01d92`](https://github.com/agent-of-empires/agent-of-empires/commit/db01d922bfb00b86b6303454a174983904648922))
- **web:** Bound ACP reconnect dial phases so a hung network can't stall in [#4340](https://github.com/agent-of-empires/agent-of-empires/pull/4340) by [@cwrau](https://github.com/cwrau) ([`9e59bee`](https://github.com/agent-of-empires/agent-of-empires/commit/9e59beeb4521512e59f173eb21db9760529c95dd))
- **session:** Confirm a reserved Claude id from its transcript in [#4321](https://github.com/agent-of-empires/agent-of-empires/pull/4321) by [@MatthewWolff](https://github.com/MatthewWolff) ([`88ee7c6`](https://github.com/agent-of-empires/agent-of-empires/commit/88ee7c6f3ece9db2b6c925a87b1cdb283b44cf8c))
- **web:** Renew push endpoints reported gone in [#4257](https://github.com/agent-of-empires/agent-of-empires/pull/4257) by [@mikemikimike](https://github.com/mikemikimike) ([`7e74af4`](https://github.com/agent-of-empires/agent-of-empires/commit/7e74af4ae99736a65db095a48410b0dbd4cb49c4))
- **acp:** Queue prompts while the adapter's compact tool call runs in [#4349](https://github.com/agent-of-empires/agent-of-empires/pull/4349) by [@cwrau](https://github.com/cwrau) ([`8a8934b`](https://github.com/agent-of-empires/agent-of-empires/commit/8a8934bf21bcba9f6e04add9d52bf25cb9078a51))
- **acp:** Clear compaction state on failure and by tool-call id in [#4350](https://github.com/agent-of-empires/agent-of-empires/pull/4350) by [@cwrau](https://github.com/cwrau) ([`f0466cb`](https://github.com/agent-of-empires/agent-of-empires/commit/f0466cb66dfaac43b51692b7db6756444cd8b1ac))
- **tui:** Preserve failed purge retry state in [#4352](https://github.com/agent-of-empires/agent-of-empires/pull/4352) by [@mikemikimike](https://github.com/mikemikimike) ([`563456d`](https://github.com/agent-of-empires/agent-of-empires/commit/563456d8a05eddd2e09628de151d15a0e16b183e))
- Mark session stopped before cli stop tears it down in [#4333](https://github.com/agent-of-empires/agent-of-empires/pull/4333) by [@maclir](https://github.com/maclir) ([`98a0ba1`](https://github.com/agent-of-empires/agent-of-empires/commit/98a0ba1f035096491e2770c49e9f6ae816a93b83))
- **deps:** Replace serde_yaml with serde-saphyr in [#4360](https://github.com/agent-of-empires/agent-of-empires/pull/4360) by [@njbrake](https://github.com/njbrake) ([`7f803be`](https://github.com/agent-of-empires/agent-of-empires/commit/7f803be6199fd01d3eb217b65367ac9457a1fefa))
- **tui:** Don't reserve empty age slot on active session rows in [#4359](https://github.com/agent-of-empires/agent-of-empires/pull/4359) by [@lucabello](https://github.com/lucabello) ([`1fe5dd4`](https://github.com/agent-of-empires/agent-of-empires/commit/1fe5dd41f9085aebdf9952d3347452f4886a864b))
- **session:** Wait for the pi transcript path only when it can still arrive in [#4356](https://github.com/agent-of-empires/agent-of-empires/pull/4356) by [@cwrau](https://github.com/cwrau) ([`deecf88`](https://github.com/agent-of-empires/agent-of-empires/commit/deecf8860019afad80702e0e57a61a995540053e))
- **plugin:** Mark sessions.message.send messages as plugin-originated in [#4354](https://github.com/agent-of-empires/agent-of-empires/pull/4354) by [@cwrau](https://github.com/cwrau) ([`300cdae`](https://github.com/agent-of-empires/agent-of-empires/commit/300cdae54a40e338ea5e39c11f725bdd32259124))
- Raise rust-version to 1.89 to match the locked graph in [#4371](https://github.com/agent-of-empires/agent-of-empires/pull/4371) by [@njbrake](https://github.com/njbrake) ([`43dfdd1`](https://github.com/agent-of-empires/agent-of-empires/commit/43dfdd13e1e53b55138becff173d0e7fcf17d2bf))
- **web:** Hold terminal scroll position when history loads or trims in [#4372](https://github.com/agent-of-empires/agent-of-empires/pull/4372) by [@klubrake](https://github.com/klubrake) ([`1094128`](https://github.com/agent-of-empires/agent-of-empires/commit/10941285d0a290cabe95b4fb16463b0a8e0ac69c))
- Address ten terminal, dashboard, build and workflow quick wins in [#4374](https://github.com/agent-of-empires/agent-of-empires/pull/4374) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9eb409a`](https://github.com/agent-of-empires/agent-of-empires/commit/9eb409a2e6a59e9474a5d4de67061389e08ffb14))
- Lower cargo build jobs to 4 and forbid detached cargo in [#4420](https://github.com/agent-of-empires/agent-of-empires/pull/4420) by [@Seluj78](https://github.com/Seluj78) ([`bae1b2a`](https://github.com/agent-of-empires/agent-of-empires/commit/bae1b2a4f76b60b07ea999f6a0a4ebd5ae2c51cf))
- **web:** Keep a view toggled while a profile response is pending in [#4414](https://github.com/agent-of-empires/agent-of-empires/pull/4414) by [@Seluj78](https://github.com/Seluj78) ([`a43d3d8`](https://github.com/agent-of-empires/agent-of-empires/commit/a43d3d8a48cd9c32e9909e93280ad87d31177f28))
- **session:** Seed COLORFGBG so OMP detects light terminals in [#4416](https://github.com/agent-of-empires/agent-of-empires/pull/4416) by [@Seluj78](https://github.com/Seluj78) ([`3d1e499`](https://github.com/agent-of-empires/agent-of-empires/commit/3d1e49985abcae6aa1c439effc2af855ba84c9c2))
- **hooks:** Route Codex hooks.json migrations through the opt-out check in [#4417](https://github.com/agent-of-empires/agent-of-empires/pull/4417) by [@Seluj78](https://github.com/Seluj78) ([`98866d8`](https://github.com/agent-of-empires/agent-of-empires/commit/98866d86943a9213d2acf0ecdca43e9d8890f904))
- **session:** Reject Codex rollouts that declare parent_thread_id in [#4418](https://github.com/agent-of-empires/agent-of-empires/pull/4418) by [@Seluj78](https://github.com/Seluj78) ([`4afdd91`](https://github.com/agent-of-empires/agent-of-empires/commit/4afdd915e1eaa12a983c8e7e2acb90e3ab021754))
- **web:** Restore AA contrast for mobile composer usage values in [#4419](https://github.com/agent-of-empires/agent-of-empires/pull/4419) by [@Seluj78](https://github.com/Seluj78) ([`4f866f9`](https://github.com/agent-of-empires/agent-of-empires/commit/4f866f9b39b4b9739c3bfc58b05c8d09dbdefb2b))
- **hooks:** Edit only the hooks entry of Hermes config.yaml in [#4422](https://github.com/agent-of-empires/agent-of-empires/pull/4422) by [@Seluj78](https://github.com/Seluj78) ([`44fff5c`](https://github.com/agent-of-empires/agent-of-empires/commit/44fff5ce8391802e2ac02e69b51b6e29788b7ced))
- **web:** Contain focus and handle Escape at compose sheet dialog level in [#4411](https://github.com/agent-of-empires/agent-of-empires/pull/4411) by [@Seluj78](https://github.com/Seluj78) ([`d5ba6b1`](https://github.com/agent-of-empires/agent-of-empires/commit/d5ba6b1f4cfad7d15613718cf0e6b5ddf869248b))
- **web:** Offset mobile Panels drawer by the top safe-area inset in [#4415](https://github.com/agent-of-empires/agent-of-empires/pull/4415) by [@Seluj78](https://github.com/Seluj78) ([`b9d51ee`](https://github.com/agent-of-empires/agent-of-empires/commit/b9d51eeedbed101152e2e52adece8970210f1d63))
- **web:** Clear the home indicator in the compose sheet and close the keyboard on Send in [#4426](https://github.com/agent-of-empires/agent-of-empires/pull/4426) by [@njbrake](https://github.com/njbrake) ([`e443d5c`](https://github.com/agent-of-empires/agent-of-empires/commit/e443d5ca440ac6bf89099d2d89169d0957a92b7a))
- **web:** Let sidebar settings yield to later server reads in [#4412](https://github.com/agent-of-empires/agent-of-empires/pull/4412) by [@Seluj78](https://github.com/Seluj78) ([`549643a`](https://github.com/agent-of-empires/agent-of-empires/commit/549643a200fe6c4118e4d7e3810209ca4d9f41f4))
- **status:** Read a reserved launch as Starting before its pane exists in [#4430](https://github.com/agent-of-empires/agent-of-empires/pull/4430) by [@njbrake](https://github.com/njbrake) ([`6070c40`](https://github.com/agent-of-empires/agent-of-empires/commit/6070c405aa064a222598f806ec7181d1fefe1779))
- **deps:** Bump rustls to 0.23.46 for RUSTSEC-2026-0346..0349 in [#4456](https://github.com/agent-of-empires/agent-of-empires/pull/4456) by [@njbrake](https://github.com/njbrake) ([`3d875e3`](https://github.com/agent-of-empires/agent-of-empires/commit/3d875e31577b3e912e1c20b591f427f8b235cd6e))
- **web:** Keep the reader's line when a width change re-wraps rows in [#4449](https://github.com/agent-of-empires/agent-of-empires/pull/4449) by [@klubrake](https://github.com/klubrake) ([`eb114ad`](https://github.com/agent-of-empires/agent-of-empires/commit/eb114ad68c1438e2a702dbc1abc43cf9243a0c5f))
- **web:** Keep terminal focus after the compose sheet's Ctrl/Cmd+Enter send in [#4450](https://github.com/agent-of-empires/agent-of-empires/pull/4450) by [@njbrake](https://github.com/njbrake) ([`61b7681`](https://github.com/agent-of-empires/agent-of-empires/commit/61b7681a6bd3d63787c34f8be728181c444b8edc))
- **web:** Type Option-layer ASCII characters in the live terminal on macOS in [#4413](https://github.com/agent-of-empires/agent-of-empires/pull/4413) by [@Seluj78](https://github.com/Seluj78) ([`28e53c0`](https://github.com/agent-of-empires/agent-of-empires/commit/28e53c01e19639c483dd7858d2065a56810cd01b))
- **prime-agent:** Support native 0.10.x runtimes in [#4357](https://github.com/agent-of-empires/agent-of-empires/pull/4357) by [@jerome-benoit](https://github.com/jerome-benoit) ([`d92b979`](https://github.com/agent-of-empires/agent-of-empires/commit/d92b979002e4ecf7639a57801e4421488899a188))
- **web:** Overlay plugin pane refreshing indicator so content does not shift in [#4434](https://github.com/agent-of-empires/agent-of-empires/pull/4434) by [@cwrau](https://github.com/cwrau) ([`b672598`](https://github.com/agent-of-empires/agent-of-empires/commit/b672598f66ba3fab5b889b753fc2c16b79b5f99d))
- **acp:** Keep the monitoring badge for untitled Monitor updates and background Bash in [#4423](https://github.com/agent-of-empires/agent-of-empires/pull/4423) by [@Seluj78](https://github.com/Seluj78) ([`31bb67f`](https://github.com/agent-of-empires/agent-of-empires/commit/31bb67f1ec27a38ab8c20de07ca6bd5b89361fea))
- **web:** Persist staged attachments in IndexedDB so photos exceed the localStorage quota in [#4452](https://github.com/agent-of-empires/agent-of-empires/pull/4452) by [@cwrau](https://github.com/cwrau) ([`05e79b4`](https://github.com/agent-of-empires/agent-of-empires/commit/05e79b4cf81d482bbec29f8839adec7821830331))
- **web:** Keep long notice timeouts from dismissing at once in [#4477](https://github.com/agent-of-empires/agent-of-empires/pull/4477) by [@WeAreResilience](https://github.com/WeAreResilience) ([`1224fe3`](https://github.com/agent-of-empires/agent-of-empires/commit/1224fe331923eda4f4414be9d1ae935e487ae28d))
- **web:** Constrain uploaded image size in user messages in [#4453](https://github.com/agent-of-empires/agent-of-empires/pull/4453) by [@cwrau](https://github.com/cwrau) ([`b6d6952`](https://github.com/agent-of-empires/agent-of-empires/commit/b6d6952419229cf856d8b80ecb6366539ffac6b0))
- **opencode:** Make the native terminal path work on both OpenCode generations in [#4307](https://github.com/agent-of-empires/agent-of-empires/pull/4307) by [@jerome-benoit](https://github.com/jerome-benoit) ([`d3c5fb6`](https://github.com/agent-of-empires/agent-of-empires/commit/d3c5fb66c2b26be9d8934f571c3f6910e77dc81a))
- **web:** Make attachment draft saves, clears and restores safe across tabs and remounts in [#4493](https://github.com/agent-of-empires/agent-of-empires/pull/4493) by [@cwrau](https://github.com/cwrau) ([`55aa4f3`](https://github.com/agent-of-empires/agent-of-empires/commit/55aa4f3672fbbd265210c0fa5d0e4774c61372f6))
- **tui:** Probe the serve daemon off the render path in [#4497](https://github.com/agent-of-empires/agent-of-empires/pull/4497) by [@Eric162](https://github.com/Eric162) ([`8222014`](https://github.com/agent-of-empires/agent-of-empires/commit/82220147ff189b4171796126b04185386f90fc70))
- **web:** Keep code block header and code in one box in [#4500](https://github.com/agent-of-empires/agent-of-empires/pull/4500) by [@cwrau](https://github.com/cwrau) ([`8e952c2`](https://github.com/agent-of-empires/agent-of-empires/commit/8e952c28c5ad6c8befb3cf32658be821c019a7f8))
- **web:** Share push health state and drop stale refresh writes in [#4512](https://github.com/agent-of-empires/agent-of-empires/pull/4512) by [@Seluj78](https://github.com/Seluj78) ([`20ae799`](https://github.com/agent-of-empires/agent-of-empires/commit/20ae7998d0d65c4206a11fa11440cc82eaed4580))
- **sandbox:** Hold the lifecycle lock through container-terminal come-up in [#4524](https://github.com/agent-of-empires/agent-of-empires/pull/4524) by [@Seluj78](https://github.com/Seluj78) ([`7d667a6`](https://github.com/agent-of-empires/agent-of-empires/commit/7d667a6c5c0333cfff498e24c0fb9704abd7a09f))
- **serve:** Serve plugin pages when Sec-Fetch-Dest is absent in [#4523](https://github.com/agent-of-empires/agent-of-empires/pull/4523) by [@njbrake](https://github.com/njbrake) ([`08c72ef`](https://github.com/agent-of-empires/agent-of-empires/commit/08c72effffc811c28781ef304ddcb70c96f0dd39))
- **web:** Open structured view on the whole last turn when it predates the loaded page in [#4511](https://github.com/agent-of-empires/agent-of-empires/pull/4511) by [@Seluj78](https://github.com/Seluj78) ([`615b6e3`](https://github.com/agent-of-empires/agent-of-empires/commit/615b6e3b63ce96f76b852c97e5e05ce91f8f5121))
- **web:** Order attachment draft revisions by the shared wall clock and free bytes when a tombstone does not fit in [#4532](https://github.com/agent-of-empires/agent-of-empires/pull/4532) by [@cwrau](https://github.com/cwrau) ([`a022f22`](https://github.com/agent-of-empires/agent-of-empires/commit/a022f22a8663af91bb9af8764de1bf06d665f88e))
- **acp:** Park rate-limited agent-initiated turns so auto-resume arms in [#4515](https://github.com/agent-of-empires/agent-of-empires/pull/4515) by [@Seluj78](https://github.com/Seluj78) ([`9d559e2`](https://github.com/agent-of-empires/agent-of-empires/commit/9d559e24da7f1c333a0218ebddb5687801951529))
- **build:** Isolate checkout metadata and Git fixtures in [#4487](https://github.com/agent-of-empires/agent-of-empires/pull/4487) by [@jerome-benoit](https://github.com/jerome-benoit) ([`111cd73`](https://github.com/agent-of-empires/agent-of-empires/commit/111cd73db72cd2a7ca72792337b4575feb0538d4))
- **web:** Gate Launch on the Docker probe only when the sandbox is on in [#4519](https://github.com/agent-of-empires/agent-of-empires/pull/4519) by [@Seluj78](https://github.com/Seluj78) ([`e3e8e41`](https://github.com/agent-of-empires/agent-of-empires/commit/e3e8e4173514fed39a4a8042ad03a83a62d5177e))


### Features

- **plugin:** Add sanitised markdown pane block (api_version 15) in [#4330](https://github.com/agent-of-empires/agent-of-empires/pull/4330) by [@cwrau](https://github.com/cwrau) ([`8c2f059`](https://github.com/agent-of-empires/agent-of-empires/commit/8c2f0596ed54befcfe860c9400703b9b6c631fa3))
- **acp:** Show the Claude /compact summary in the structured view in [#4311](https://github.com/agent-of-empires/agent-of-empires/pull/4311) by [@Seluj78](https://github.com/Seluj78) ([`bd6dd8c`](https://github.com/agent-of-empires/agent-of-empires/commit/bd6dd8caefa6695ee3ead9af607848ca2254049c))
- **tui:** Terminal-view footer echoing the last sent prompt in [#4324](https://github.com/agent-of-empires/agent-of-empires/pull/4324) by [@maciejbak85](https://github.com/maciejbak85) ([`b335a21`](https://github.com/agent-of-empires/agent-of-empires/commit/b335a219163db8491525ade312d319df2a1b6db2))
- **plugin:** Push session.status.changed to workers in [#4299](https://github.com/agent-of-empires/agent-of-empires/pull/4299) by [@cwrau](https://github.com/cwrau) ([`8c4d3ee`](https://github.com/agent-of-empires/agent-of-empires/commit/8c4d3ee91933c4a2de1cc4e390a92e9781677cfc))
- **plugin:** Add trashed, workspace_repos and worktree to sessions.list in [#4337](https://github.com/agent-of-empires/agent-of-empires/pull/4337) by [@cwrau](https://github.com/cwrau) ([`d5148a3`](https://github.com/agent-of-empires/agent-of-empires/commit/d5148a32c61919add8b473333aa6985bb1eab49a))
- **plugin:** Add sessions.message.send RPC to message any session in [#4339](https://github.com/agent-of-empires/agent-of-empires/pull/4339) by [@cwrau](https://github.com/cwrau) ([`ace958d`](https://github.com/agent-of-empires/agent-of-empires/commit/ace958d905cf7fbdb5215e38d285eed515e2a2ec))
- **tui:** Add a setting to hide the shortcut bar in [#4345](https://github.com/agent-of-empires/agent-of-empires/pull/4345) by [@a81x](https://github.com/a81x) ([`d7c90e2`](https://github.com/agent-of-empires/agent-of-empires/commit/d7c90e2ab42bd8bde29f45288f7785f580f345f0))
- **web:** Enable terminal diff comments in [#4346](https://github.com/agent-of-empires/agent-of-empires/pull/4346) by [@athal7](https://github.com/athal7) ([`8e70782`](https://github.com/agent-of-empires/agent-of-empires/commit/8e7078253c1821ea7b91978dddc04ed8892fea49))
- **session:** Add start-in-container per-project override in [#4338](https://github.com/agent-of-empires/agent-of-empires/pull/4338) by [@cwrau](https://github.com/cwrau) ([`1c4baf8`](https://github.com/agent-of-empires/agent-of-empires/commit/1c4baf81cf773d24a7d4dbe197adf2bca66e15ba))
- **web:** Copy table as markdown in [#4331](https://github.com/agent-of-empires/agent-of-empires/pull/4331) by [@cwrau](https://github.com/cwrau) ([`c285bb6`](https://github.com/agent-of-empires/agent-of-empires/commit/c285bb6c2b6b1ff083d2d370fcd44f61692c73a0))
- **process:** Run sessions in per-session systemd scopes in [#4355](https://github.com/agent-of-empires/agent-of-empires/pull/4355) by [@cwrau](https://github.com/cwrau) ([`125b2b1`](https://github.com/agent-of-empires/agent-of-empires/commit/125b2b15ce684e1eefcea8ffdfeccd39397999df))
- **hermes:** Capture host Hermes conversations from the foreground pre_llm_call hook in [#4265](https://github.com/agent-of-empires/agent-of-empires/pull/4265) by [@angelogalanti](https://github.com/angelogalanti) ([`7599d32`](https://github.com/agent-of-empires/agent-of-empires/commit/7599d32482a00778fd93bf0cee261eec383a35a6))
- **web:** Count plugin warn/danger row-column tones as sidebar attention in [#4451](https://github.com/agent-of-empires/agent-of-empires/pull/4451) by [@lucabello](https://github.com/lucabello) ([`586c0a3`](https://github.com/agent-of-empires/agent-of-empires/commit/586c0a384f83ded9e252abe583a37d4cd1de0f19))
- **acp:** Add setting to auto-dismiss or hide agent notices in [#4435](https://github.com/agent-of-empires/agent-of-empires/pull/4435) by [@cwrau](https://github.com/cwrau) ([`33fd05f`](https://github.com/agent-of-empires/agent-of-empires/commit/33fd05f750f279b83e7bf4a0b0eeb11355dacd78))
- **cli:** Add --generated-name to name a worktree session after a generated civilization instead of the branch in [#4436](https://github.com/agent-of-empires/agent-of-empires/pull/4436) by [@cwrau](https://github.com/cwrau) ([`55db6f0`](https://github.com/agent-of-empires/agent-of-empires/commit/55db6f0f1147f00e58cd57e09c08d0be6121e946))
- **plugins:** Page UI slot in the manifest and an endpoint serving the page bundle in [#4478](https://github.com/agent-of-empires/agent-of-empires/pull/4478) by [@Seluj78](https://github.com/Seluj78) ([`0318e64`](https://github.com/agent-of-empires/agent-of-empires/commit/0318e64e79e17917b8685ef25a744be25a42012d))
- **web:** Render plugin pages full width in a sandboxed iframe with TopBar and palette entries in [#4495](https://github.com/agent-of-empires/agent-of-empires/pull/4495) by [@Seluj78](https://github.com/Seluj78) ([`5e45d81`](https://github.com/agent-of-empires/agent-of-empires/commit/5e45d81c0e6e1b8b77ef2cd7e03c3e95fd45e413))
- **plugins:** Header-start top-bar slot and order for global chips in [#4522](https://github.com/agent-of-empires/agent-of-empires/pull/4522) by [@Seluj78](https://github.com/Seluj78) ([`aecc22c`](https://github.com/agent-of-empires/agent-of-empires/commit/aecc22c293685720e8e5be2f1446fe67e7bf34d9))
- **web:** PostMessage bridge v1 for plugin pages in [#4514](https://github.com/agent-of-empires/agent-of-empires/pull/4514) by [@Seluj78](https://github.com/Seluj78) ([`180c2db`](https://github.com/agent-of-empires/agent-of-empires/commit/180c2db5359113193d1959ceb586a9657390d303))



### New Contributors

- [@WeAreResilience](https://github.com/WeAreResilience) made their first contribution in [#4477](https://github.com/agent-of-empires/agent-of-empires/pull/4477)
- [@lucabello](https://github.com/lucabello) made their first contribution in [#4451](https://github.com/agent-of-empires/agent-of-empires/pull/4451)
- [@maclir](https://github.com/maclir) made their first contribution in [#4333](https://github.com/agent-of-empires/agent-of-empires/pull/4333)
- [@maciejbak85](https://github.com/maciejbak85) made their first contribution in [#4324](https://github.com/agent-of-empires/agent-of-empires/pull/4324)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.19.0...v1.20.0
## [1.19.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.19.0) - 2026-10-08



### Bug Fixes

- **hooks:** Clear the agent hook acknowledgement from the CLI (#4159) in [#4178](https://github.com/agent-of-empires/agent-of-empires/pull/4178) by [@jerome-benoit](https://github.com/jerome-benoit) ([`dd08a9b`](https://github.com/agent-of-empires/agent-of-empires/commit/dd08a9bfa2e0a081bf360adbe3ebb11b2af6ef3c))
- **sandbox:** Accept an unlinked replaced file bind in the v033 mount proof in [#4230](https://github.com/agent-of-empires/agent-of-empires/pull/4230) by [@njbrake](https://github.com/njbrake) ([`5d61025`](https://github.com/agent-of-empires/agent-of-empires/commit/5d61025189fd35c8bc48be61b1f8a507ef43ab73))
- **github:** Rename bug report form to meet GitHub's name length in [#4229](https://github.com/agent-of-empires/agent-of-empires/pull/4229) by [@njbrake](https://github.com/njbrake) ([`cab20cd`](https://github.com/agent-of-empires/agent-of-empires/commit/cab20cd69e9df218edf70356651b01ea930dd752))
- **worktree:** Preserve exact submodule paths during relocation in [#4228](https://github.com/agent-of-empires/agent-of-empires/pull/4228) by [@mikemikimike](https://github.com/mikemikimike) ([`3f1e65d`](https://github.com/agent-of-empires/agent-of-empires/commit/3f1e65d459f26d47f74d3069037663c3cfca10cf))
- **clippy:** Allow deprecated fetch_update until the MSRV reaches 1.99 in [#4246](https://github.com/agent-of-empires/agent-of-empires/pull/4246) by [@njbrake](https://github.com/njbrake) ([`87640fd`](https://github.com/agent-of-empires/agent-of-empires/commit/87640fdbd8f6cbd48027851c2bedd8879cd5cf62))
- **sandbox:** Defer only the unprovable sandbox in v033 recovery exposure in [#4245](https://github.com/agent-of-empires/agent-of-empires/pull/4245) by [@njbrake](https://github.com/njbrake) ([`000c672`](https://github.com/agent-of-empires/agent-of-empires/commit/000c6724e245de7d1ade2dbb865a5fa4e48f9b13))
- **web:** Add Enter to the keyboard-closed mobile toolbar and raise it off the home indicator in [#4247](https://github.com/agent-of-empires/agent-of-empires/pull/4247) by [@njbrake](https://github.com/njbrake) ([`cd5f14b`](https://github.com/agent-of-empires/agent-of-empires/commit/cd5f14b5d3b477aa40eebbdc7d99138fef2f7b36))
- **git:** Run worktree removal at background priority on macOS in [#4244](https://github.com/agent-of-empires/agent-of-empires/pull/4244) by [@Eric162](https://github.com/Eric162) ([`2a79968`](https://github.com/agent-of-empires/agent-of-empires/commit/2a799686c03224021886ef09ae06316b52dcc938))
- **web:** Keep the sidebar context menu open for in-place settings and fix mobile sidebar insets in [#4258](https://github.com/agent-of-empires/agent-of-empires/pull/4258) by [@njbrake](https://github.com/njbrake) ([`93b01e5`](https://github.com/agent-of-empires/agent-of-empires/commit/93b01e5b27c32d35c28a31ce16d1a5087c1ff11d))
- **web:** Make the mobile view picker a right-side drawer with a shared swipe rule in [#4259](https://github.com/agent-of-empires/agent-of-empires/pull/4259) by [@njbrake](https://github.com/njbrake) ([`04cb66d`](https://github.com/agent-of-empires/agent-of-empires/commit/04cb66d646f3b57d25864ae2712972745330d493))
- **acp:** Raise the claude-agent-acp floor to 0.82.0 in [#4251](https://github.com/agent-of-empires/agent-of-empires/pull/4251) by [@Seluj78](https://github.com/Seluj78) ([`34253d3`](https://github.com/agent-of-empires/agent-of-empires/commit/34253d373c61678255b3c0713ec46c96f395a1a9))
- **daemon:** Preserve queued prompts across in-flight disk reloads in [#4266](https://github.com/agent-of-empires/agent-of-empires/pull/4266) by [@jerome-benoit](https://github.com/jerome-benoit) ([`989f1f6`](https://github.com/agent-of-empires/agent-of-empires/commit/989f1f6b7c4de502502828b89aaae21f7cd34040))
- **containers:** Isolate Podman conmon from systemd invocation in [#4267](https://github.com/agent-of-empires/agent-of-empires/pull/4267) by [@mikemikimike](https://github.com/mikemikimike) ([`76082dd`](https://github.com/agent-of-empires/agent-of-empires/commit/76082dd2601afbf0ec8efd2c9736fb6373c42b10))
- **tui:** Keep tool config when reselecting the current tool in [#4278](https://github.com/agent-of-empires/agent-of-empires/pull/4278) by [@njbrake](https://github.com/njbrake) ([`fe03fdf`](https://github.com/agent-of-empires/agent-of-empires/commit/fe03fdfbc78a8641c723b9e9b5c88e607710c175))
- **web:** Allow blob: images in the dashboard CSP in [#4281](https://github.com/agent-of-empires/agent-of-empires/pull/4281) by [@cwrau](https://github.com/cwrau) ([`96c48ac`](https://github.com/agent-of-empires/agent-of-empires/commit/96c48acd7dda7daaf63b9bfac1aa774709a8fe6d))
- **plugin:** Add --yes to plugin update in [#4305](https://github.com/agent-of-empires/agent-of-empires/pull/4305) by [@cwrau](https://github.com/cwrau) ([`e15431d`](https://github.com/agent-of-empires/agent-of-empires/commit/e15431d3f137c583abcb844babda4c1096602d72))
- **acp-client:** Step up an unelevated passphrase session on demand in [#4304](https://github.com/agent-of-empires/agent-of-empires/pull/4304) by [@cwrau](https://github.com/cwrau) ([`d4745f2`](https://github.com/agent-of-empires/agent-of-empires/commit/d4745f2460166071d102c7cc676fb5e828d3b33a))
- **web:** Reuse the project picker in the Add project modal in [#4310](https://github.com/agent-of-empires/agent-of-empires/pull/4310) by [@Seluj78](https://github.com/Seluj78) ([`1e2b121`](https://github.com/agent-of-empires/agent-of-empires/commit/1e2b1217e1c3333dffdb2358d2cf4a4dc5a9ae28))
- **omp:** Detect generic approval selectors in [#4295](https://github.com/agent-of-empires/agent-of-empires/pull/4295) by [@athal7](https://github.com/athal7) ([`75dea0a`](https://github.com/agent-of-empires/agent-of-empires/commit/75dea0ac59a43887b25533eebe06fafab3e6afe5))


### Features

- **web:** Streamline new session, settings, and session menu UX in [#4201](https://github.com/agent-of-empires/agent-of-empires/pull/4201) by [@njbrake](https://github.com/njbrake) ([`e1d7e39`](https://github.com/agent-of-empires/agent-of-empires/commit/e1d7e39c80d568ce69b9a4dc4cedc49abefbcdad))
- **tui:** Custom row order (like in agent deck), mnemonic sort picker, and jump-to-active… in [#4221](https://github.com/agent-of-empires/agent-of-empires/pull/4221) by [@abaro-net](https://github.com/abaro-net) ([`f69a4a1`](https://github.com/agent-of-empires/agent-of-empires/commit/f69a4a1f0caaaab55bfc4eb1a2c122102c094fb5))
- **tui:** Add a toggle for the session age column and keep it aligned in [#4262](https://github.com/agent-of-empires/agent-of-empires/pull/4262) by [@njbrake](https://github.com/njbrake) ([`b00bd66`](https://github.com/agent-of-empires/agent-of-empires/commit/b00bd66a531404bfdb937841a0e620835bc9f141))
- **tui:** Numeric hotkeys for the New Session tool selector in [#4264](https://github.com/agent-of-empires/agent-of-empires/pull/4264) by [@angelogalanti](https://github.com/angelogalanti) ([`5a349e6`](https://github.com/agent-of-empires/agent-of-empires/commit/5a349e67f320af681f740504e07c3ab6f33a1973))
- **tui:** Mark favorites with a themed star in a left gutter in [#4274](https://github.com/agent-of-empires/agent-of-empires/pull/4274) by [@njbrake](https://github.com/njbrake) ([`00f8b4e`](https://github.com/agent-of-empires/agent-of-empires/commit/00f8b4ef18947a28bfb3030b5ab62655ccab0d5a))
- **acp:** Surface the claude-agent-acp auth identity in the session UI in [#4254](https://github.com/agent-of-empires/agent-of-empires/pull/4254) by [@Seluj78](https://github.com/Seluj78) ([`5fa9fd4`](https://github.com/agent-of-empires/agent-of-empires/commit/5fa9fd4de6ad98e9f76d0b74e7398aee0069ac89))
- **tui:** Accept a second stop key press as the stop confirm in [#4272](https://github.com/agent-of-empires/agent-of-empires/pull/4272) by [@abaro-net](https://github.com/abaro-net) ([`829d5ab`](https://github.com/agent-of-empires/agent-of-empires/commit/829d5abc67b4b9636a9502ef4039d3c17cc87016))
- **acp:** Consume claude-agent-acp session notices as dismissible advisories in [#4253](https://github.com/agent-of-empires/agent-of-empires/pull/4253) by [@Seluj78](https://github.com/Seluj78) ([`dbec90f`](https://github.com/agent-of-empires/agent-of-empires/commit/dbec90f617377ee716bf6bc81d999ba0afc97bed))
- **plugin:** Add string_list setting and object-list field type in [#4294](https://github.com/agent-of-empires/agent-of-empires/pull/4294) by [@cwrau](https://github.com/cwrau) ([`67de026`](https://github.com/agent-of-empires/agent-of-empires/commit/67de026167b30a17c527840bab50c58d399d9825))
- **tui:** Carry the selected session's agent, view and sandbox into N in [#4268](https://github.com/agent-of-empires/agent-of-empires/pull/4268) by [@abaro-net](https://github.com/abaro-net) ([`e072bbe`](https://github.com/agent-of-empires/agent-of-empires/commit/e072bbecc5cf56a4c137c46d7672c8ebf0a94e73))
- **web:** Add per-block line wrap toggle for tool output in [#4297](https://github.com/agent-of-empires/agent-of-empires/pull/4297) by [@cwrau](https://github.com/cwrau) ([`e90a2b9`](https://github.com/agent-of-empires/agent-of-empires/commit/e90a2b9e89eb2a7e6f0fb7949c3a47ba1bc4e2d0))
- **serve:** Notify systemd when ready via sd_notify in [#4303](https://github.com/agent-of-empires/agent-of-empires/pull/4303) by [@cwrau](https://github.com/cwrau) ([`f4b32ae`](https://github.com/agent-of-empires/agent-of-empires/commit/f4b32ae224d17e59e711ede96e82572ad67461fc))
- **plugin:** Cycle grouped badge items on click in [#4298](https://github.com/agent-of-empires/agent-of-empires/pull/4298) by [@cwrau](https://github.com/cwrau) ([`a4d72cc`](https://github.com/agent-of-empires/agent-of-empires/commit/a4d72cc5ed7b5b2712fd14671e8fbe7bc9eb939c))
- **session:** Name the agent's session from a typed title on first l… in [#4296](https://github.com/agent-of-empires/agent-of-empires/pull/4296) by [@abaro-net](https://github.com/abaro-net) ([`6a42d96`](https://github.com/agent-of-empires/agent-of-empires/commit/6a42d96ef48995cbc8668b5dde0d85512666b631))
- **acp:** Switch a loaded Claude session between API, Bedrock, and Vertex in [#4256](https://github.com/agent-of-empires/agent-of-empires/pull/4256) by [@Seluj78](https://github.com/Seluj78) ([`de30ff8`](https://github.com/agent-of-empires/agent-of-empires/commit/de30ff870ebd459a4f58232ad69f36139b57b946))
- **session:** Support native Pi conversation forking in [#4314](https://github.com/agent-of-empires/agent-of-empires/pull/4314) by [@alonz](https://github.com/alonz) ([`914cee1`](https://github.com/agent-of-empires/agent-of-empires/commit/914cee18eb34f3e4d019c43bb189896b1c94d8b6))
- **acp:** Import sessions from any agent that lists them in [#4313](https://github.com/agent-of-empires/agent-of-empires/pull/4313) by [@sripwoud](https://github.com/sripwoud) ([`8272a8a`](https://github.com/agent-of-empires/agent-of-empires/commit/8272a8affe97741e50a78eb49c0966a38d2472e4))
- **tui:** Empty trash from the command palette and d on the Trash header in [#4316](https://github.com/agent-of-empires/agent-of-empires/pull/4316) by [@Eric162](https://github.com/Eric162) ([`dffc254`](https://github.com/agent-of-empires/agent-of-empires/commit/dffc254c7313e475dfb7c5f6707faa763809f720))
- **tui:** Hide stopped sessions inside groups with y in [#4273](https://github.com/agent-of-empires/agent-of-empires/pull/4273) by [@abaro-net](https://github.com/abaro-net) ([`1dd6abd`](https://github.com/agent-of-empires/agent-of-empires/commit/1dd6abd5820e379c6c33b5d8325341c2d2a5173d))



### New Contributors

- [@abaro-net](https://github.com/abaro-net) made their first contribution in [#4273](https://github.com/agent-of-empires/agent-of-empires/pull/4273)
- [@sripwoud](https://github.com/sripwoud) made their first contribution in [#4313](https://github.com/agent-of-empires/agent-of-empires/pull/4313)
- [@alonz](https://github.com/alonz) made their first contribution in [#4314](https://github.com/agent-of-empires/agent-of-empires/pull/4314)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.18.0...v1.19.0
## [1.18.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.18.0) - 2026-09-30



### Bug Fixes

- **session:** Preserve Pi transcript path across poller shutdown in [#4123](https://github.com/agent-of-empires/agent-of-empires/pull/4123) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e72d73f`](https://github.com/agent-of-empires/agent-of-empires/commit/e72d73f0a28ee9f3532b8bf7772536b5c45290db))
- **acp-client:** Authenticate against passphrase daemons via login fallback in [#3999](https://github.com/agent-of-empires/agent-of-empires/pull/3999) by [@cwrau](https://github.com/cwrau) ([`5e79d24`](https://github.com/agent-of-empires/agent-of-empires/commit/5e79d248f8e231b30b196a1c0ded3964cf3a30df))
- **web:** Submit AskUserQuestion form on Enter, not just Submit click in [#4132](https://github.com/agent-of-empires/agent-of-empires/pull/4132) by [@cwrau](https://github.com/cwrau) ([`6c7d78a`](https://github.com/agent-of-empires/agent-of-empires/commit/6c7d78a62730001042f9755f44266296ea4ff686))
- **web:** Make free-text question answers multiline in [#4146](https://github.com/agent-of-empires/agent-of-empires/pull/4146) by [@cwrau](https://github.com/cwrau) ([`194a395`](https://github.com/agent-of-empires/agent-of-empires/commit/194a39503ab0b5ae0016c090fa182f51d020dc63))
- **acp:** Preserve the implicit Claude store on spawn and respawn in [#4134](https://github.com/agent-of-empires/agent-of-empires/pull/4134) by [@jerome-benoit](https://github.com/jerome-benoit) ([`c326d1d`](https://github.com/agent-of-empires/agent-of-empires/commit/c326d1d0797e7f972b2364f54232fac66e58f97b))
- **session:** Resume pins the migration left unattributed in [#4140](https://github.com/agent-of-empires/agent-of-empires/pull/4140) by [@jerome-benoit](https://github.com/jerome-benoit) ([`f854c46`](https://github.com/agent-of-empires/agent-of-empires/commit/f854c46d17db438f6170906eafbf2c8dcdc4f27d))
- **session:** Keep Pi ownership stable before transcript publication in [#4115](https://github.com/agent-of-empires/agent-of-empires/pull/4115) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e019ffd`](https://github.com/agent-of-empires/agent-of-empires/commit/e019ffd5f445bc44e2c211d79e7c9349303b8efa))
- **plugin:** Count only in-flight sessions against the per-plugin cap in [#4120](https://github.com/agent-of-empires/agent-of-empires/pull/4120) by [@cwrau](https://github.com/cwrau) ([`16ca70d`](https://github.com/agent-of-empires/agent-of-empires/commit/16ca70d1ae15902ec8b5e7212c8873b6031fb360))
- **session:** Warn when a recorded Claude store overrides agent_config_dir in [#4142](https://github.com/agent-of-empires/agent-of-empires/pull/4142) by [@jerome-benoit](https://github.com/jerome-benoit) ([`a9da36f`](https://github.com/agent-of-empires/agent-of-empires/commit/a9da36f200237bdb6fefe19d645e5fbe94afbd7a))
- **session:** Re-probe on a schedule when a session has nothing to poll in [#4141](https://github.com/agent-of-empires/agent-of-empires/pull/4141) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9dc6fca`](https://github.com/agent-of-empires/agent-of-empires/commit/9dc6fcac5faa4f2c60651548c0f47f6eee35a5e1))
- **session:** Compare sandboxed capture peers on their per-session store in [#4143](https://github.com/agent-of-empires/agent-of-empires/pull/4143) by [@jerome-benoit](https://github.com/jerome-benoit) ([`b38a364`](https://github.com/agent-of-empires/agent-of-empires/commit/b38a3641dcc3dfec399423d1962bdef0b5242a63))
- **session:** Report why an explicit resume or fork is refused (#4137 point 3) in [#4147](https://github.com/agent-of-empires/agent-of-empires/pull/4147) by [@jerome-benoit](https://github.com/jerome-benoit) ([`942407c`](https://github.com/agent-of-empires/agent-of-empires/commit/942407c23d7196b7b4c1694a5004b1523341fb52))
- **migrations:** Take a recovery backup before a migration retypes a field in [#4152](https://github.com/agent-of-empires/agent-of-empires/pull/4152) by [@jerome-benoit](https://github.com/jerome-benoit) ([`859def7`](https://github.com/agent-of-empires/agent-of-empires/commit/859def7de204ffac7bfb6a7fdf0d36eedd043662))
- Cast the explicit file mode to mode_t so the Darwin build compiles in [#4174](https://github.com/agent-of-empires/agent-of-empires/pull/4174) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9d1d395`](https://github.com/agent-of-empires/agent-of-empires/commit/9d1d3956d5e0165e290b6e7b89c697cd55404eac))
- **migrations:** Name the path when v027 fails to copy a store tree (#4175) in [#4176](https://github.com/agent-of-empires/agent-of-empires/pull/4176) by [@njbrake](https://github.com/njbrake) ([`2b54642`](https://github.com/agent-of-empires/agent-of-empires/commit/2b546424ba205519b6420b7eacf166654c6205f7))
- **test:** Assert the macOS host Codex refusal and join wrapped pane rows in [#4181](https://github.com/agent-of-empires/agent-of-empires/pull/4181) by [@njbrake](https://github.com/njbrake) ([`ffe2a79`](https://github.com/agent-of-empires/agent-of-empires/commit/ffe2a79aca12bfd0bf66b52d59230aabd32a08da))
- **tmux:** Recognize live omp confirmation selectors in [#4182](https://github.com/agent-of-empires/agent-of-empires/pull/4182) by [@athal7](https://github.com/athal7) ([`a4a669f`](https://github.com/agent-of-empires/agent-of-empires/commit/a4a669f8ef9d0b98a96dd353d2fd740e07f94093))
- **cli:** Keep personal hooks on declined trust and config agent args on import in [#4197](https://github.com/agent-of-empires/agent-of-empires/pull/4197) by [@njbrake](https://github.com/njbrake) ([`34ea0ab`](https://github.com/agent-of-empires/agent-of-empires/commit/34ea0ab9c17724fc3821bcb0a697fe6a6642a309))
- **web:** Harden plugin hrefs, describe dialogs, cap tool groups at 10 in [#4195](https://github.com/agent-of-empires/agent-of-empires/pull/4195) by [@njbrake](https://github.com/njbrake) ([`db6cbaa`](https://github.com/agent-of-empires/agent-of-empires/commit/db6cbaa6027bfbc0eaa85b5da15373d1f6b6a5ac))
- **session:** Apply yolo default on import and share agent config defaults in [#4202](https://github.com/agent-of-empires/agent-of-empires/pull/4202) by [@njbrake](https://github.com/njbrake) ([`fb4959c`](https://github.com/agent-of-empires/agent-of-empires/commit/fb4959c287bdc7070cb8fb7b95b6de6911c45e05))
- **acp-client:** Release a settled outcome when a relay to the crate fails in [#4177](https://github.com/agent-of-empires/agent-of-empires/pull/4177) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3d66a0a`](https://github.com/agent-of-empires/agent-of-empires/commit/3d66a0a851716fc608bd5f7eed819966394dd183))
- **sandbox:** Seed only the launching store and let Ctrl-C cancel creation in [#4187](https://github.com/agent-of-empires/agent-of-empires/pull/4187) by [@njbrake](https://github.com/njbrake) ([`173fc8c`](https://github.com/agent-of-empires/agent-of-empires/commit/173fc8ce706213869acd95a01c8a1493891e6075))
- **trash:** Express retention in minutes and sweep at a matching cadence in [#4189](https://github.com/agent-of-empires/agent-of-empires/pull/4189) by [@njbrake](https://github.com/njbrake) ([`5d29c0a`](https://github.com/agent-of-empires/agent-of-empires/commit/5d29c0ab52fa09de364237f3124e8444b84ddaad))
- **tui:** Align home preview input with what is painted in [#4198](https://github.com/agent-of-empires/agent-of-empires/pull/4198) by [@njbrake](https://github.com/njbrake) ([`952d3bf`](https://github.com/agent-of-empires/agent-of-empires/commit/952d3bfc12d71c1137cb5392c356812cb9b896c3))
- **web:** Describe only prompt dialogs and correct plugin href docs in [#4209](https://github.com/agent-of-empires/agent-of-empires/pull/4209) by [@njbrake](https://github.com/njbrake) ([`7c8a49a`](https://github.com/agent-of-empires/agent-of-empires/commit/7c8a49aedc7d8a4889ef30cd876807625ff44d66))
- **acp:** Refresh claude adapter for sonnet 5.5 in [#4210](https://github.com/agent-of-empires/agent-of-empires/pull/4210) by [@NicoCastillo](https://github.com/NicoCastillo) ([`f42cfa8`](https://github.com/agent-of-empires/agent-of-empires/commit/f42cfa8e95ef53be975373075d0f0eeca29d18e5))
- **web:** Read every setting from the layer it was saved to in [#4145](https://github.com/agent-of-empires/agent-of-empires/pull/4145) by [@matthewpwatkins](https://github.com/matthewpwatkins) ([`691b768`](https://github.com/agent-of-empires/agent-of-empires/commit/691b768e7deee949fb7d8fe5c10867be0f7bcb3f))
- **acp:** Prevent auto-resume from reinstalling a superseded continuation in [#4179](https://github.com/agent-of-empires/agent-of-empires/pull/4179) by [@jerome-benoit](https://github.com/jerome-benoit) ([`88b232a`](https://github.com/agent-of-empires/agent-of-empires/commit/88b232a181b24f5588ff837ea4b34f26325e7648))
- **acp:** Reject agent-supplied prompt completion markers in [#4218](https://github.com/agent-of-empires/agent-of-empires/pull/4218) by [@mikemikimike](https://github.com/mikemikimike) ([`996315a`](https://github.com/agent-of-empires/agent-of-empires/commit/996315a7967419e130f09a07639f395f04ecf730))
- **acp:** Refuse no-revive prompts for dead workers in [#4219](https://github.com/agent-of-empires/agent-of-empires/pull/4219) by [@mikemikimike](https://github.com/mikemikimike) ([`7a8b943`](https://github.com/agent-of-empires/agent-of-empires/commit/7a8b943b0543794d36bae38b23ff622c154fd284))


### Features

- **web:** Open changed files from the diff menu in [#4130](https://github.com/agent-of-empires/agent-of-empires/pull/4130) by [@SanderVocke](https://github.com/SanderVocke) ([`065e618`](https://github.com/agent-of-empires/agent-of-empires/commit/065e618a8382d59672ba7c9adbcc98eee7b3fb99))
- **session:** Add smart-rename override for scratch sessions in [#4138](https://github.com/agent-of-empires/agent-of-empires/pull/4138) by [@cwrau](https://github.com/cwrau) ([`64ce01a`](https://github.com/agent-of-empires/agent-of-empires/commit/64ce01acdfe99be0da86194f4d8044d6f158a5c0))
- **codex:** Resume host Codex panes from their SessionStart id in [#4098](https://github.com/agent-of-empires/agent-of-empires/pull/4098) by [@hairbui76](https://github.com/hairbui76) ([`af55988`](https://github.com/agent-of-empires/agent-of-empires/commit/af5598896833a353bd5668c1755bee712065dc6a))
- Restore trashed sessions from the right-click menu and refuse to start archived or trashed sessions in [#4118](https://github.com/agent-of-empires/agent-of-empires/pull/4118) by [@njbrake](https://github.com/njbrake) ([`f199323`](https://github.com/agent-of-empires/agent-of-empires/commit/f199323b000b72c3a61e433958e8d50829fcda65))
- **github:** Add bug, feature and question issue forms in [#4188](https://github.com/agent-of-empires/agent-of-empires/pull/4188) by [@njbrake](https://github.com/njbrake) ([`16876b1`](https://github.com/agent-of-empires/agent-of-empires/commit/16876b1fd6e3ad4da1a93add6973a7b6c6e239d4))
- **web:** Rework mobile live view input and push health in [#4196](https://github.com/agent-of-empires/agent-of-empires/pull/4196) by [@njbrake](https://github.com/njbrake) ([`9bf73e1`](https://github.com/agent-of-empires/agent-of-empires/commit/9bf73e108a7c8691c1f8f7ae53f656b3b30143d0))
- **web:** Open any file from the Files pane in [#4199](https://github.com/agent-of-empires/agent-of-empires/pull/4199) by [@SanderVocke](https://github.com/SanderVocke) ([`288d08e`](https://github.com/agent-of-empires/agent-of-empires/commit/288d08ea78750f62969a3d9cc70623a3e43f7c62))
- **tui:** Hover and click support for every modal and popup in [#4200](https://github.com/agent-of-empires/agent-of-empires/pull/4200) by [@njbrake](https://github.com/njbrake) ([`e93abae`](https://github.com/agent-of-empires/agent-of-empires/commit/e93abae2ab30506299b0d9ed2dd48045f23a11c8))



### New Contributors

- [@SanderVocke](https://github.com/SanderVocke) made their first contribution in [#4199](https://github.com/agent-of-empires/agent-of-empires/pull/4199)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.17.2...v1.18.0
## [1.17.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.17.2) - 2026-09-25



### Bug Fixes

- **tui:** Skip ineligible poller repairs in [#4133](https://github.com/agent-of-empires/agent-of-empires/pull/4133) by [@jerome-benoit](https://github.com/jerome-benoit) ([`15f9cc9`](https://github.com/agent-of-empires/agent-of-empires/commit/15f9cc99cd0f9264daa81dee750253a2822f13f5))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.17.1...v1.17.2
## [1.17.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.17.1) - 2026-09-25



### Bug Fixes

- Keep a shared worktree when its ownership check is incomplete or racing in [#4112](https://github.com/agent-of-empires/agent-of-empires/pull/4112) by [@njbrake](https://github.com/njbrake) ([`2ee625b`](https://github.com/agent-of-empires/agent-of-empires/commit/2ee625be315527c6e9b74697c20535bf26007b00))
- Seed only declared configuration out of native agent stores in [#3981](https://github.com/agent-of-empires/agent-of-empires/pull/3981) by [@jerome-benoit](https://github.com/jerome-benoit) ([`f74ac60`](https://github.com/agent-of-empires/agent-of-empires/commit/f74ac60194dbcb5a3a0bc87bc2ae77919b27e8e9))
- **sandbox:** Follow-ups to sandbox content isolation in [#4117](https://github.com/agent-of-empires/agent-of-empires/pull/4117) by [@njbrake](https://github.com/njbrake) ([`9721307`](https://github.com/agent-of-empires/agent-of-empires/commit/9721307ede4ebb02e767379d2cf0588fc38c851d))
- **web:** Let plugin pane row text wrap in narrow columns in [#4090](https://github.com/agent-of-empires/agent-of-empires/pull/4090) by [@cwrau](https://github.com/cwrau) ([`a687c87`](https://github.com/agent-of-empires/agent-of-empires/commit/a687c87674a4e0981ed0a7abea808cbec588b2bf))
- **session:** Don't export CLAUDE_CONFIG_DIR for the default Claude store in [#4122](https://github.com/agent-of-empires/agent-of-empires/pull/4122) by [@njbrake](https://github.com/njbrake) ([`9fe4ab4`](https://github.com/agent-of-empires/agent-of-empires/commit/9fe4ab4ad320d199f5360e8b1e1e7265ebcde74c))


### Features

- **web:** Show unread/waiting counts on the sidebar toggle in [#4099](https://github.com/agent-of-empires/agent-of-empires/pull/4099) by [@cwrau](https://github.com/cwrau) ([`17a3e95`](https://github.com/agent-of-empires/agent-of-empires/commit/17a3e9599b31c5b13a09412fe329ae46384ee7f1))
- **plugin:** Allow relative UI-link hrefs, navigate same-origin links in-app in [#4089](https://github.com/agent-of-empires/agent-of-empires/pull/4089) by [@cwrau](https://github.com/cwrau) ([`e6f89c1`](https://github.com/agent-of-empires/agent-of-empires/commit/e6f89c1d04ef24d6e998e13bcd009f87d904aaee))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.17.0...v1.17.1
## [1.17.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.17.0) - 2026-09-24



### Bug Fixes

- **session:** Compare hook-path consent by target, not by path string in [#4023](https://github.com/agent-of-empires/agent-of-empires/pull/4023) by [@hairbui76](https://github.com/hairbui76) ([`c31bdd6`](https://github.com/agent-of-empires/agent-of-empires/commit/c31bdd61b871a1a846c0290bab205665a25d7e53))
- **acp:** Don't re-render a rate-limit continuation as a new user message in [#4041](https://github.com/agent-of-empires/agent-of-empires/pull/4041) by [@cwrau](https://github.com/cwrau) ([`070d13c`](https://github.com/agent-of-empires/agent-of-empires/commit/070d13cc412fc275f897005f904bb607db33b7db))
- **web:** Show sub agents panel on mobile view in [#4039](https://github.com/agent-of-empires/agent-of-empires/pull/4039) by [@cwrau](https://github.com/cwrau) ([`024477a`](https://github.com/agent-of-empires/agent-of-empires/commit/024477a18dec59fb01d388eb6f8a749e7faea1cb))
- **acp:** Remind the agent to re-arm a Monitor after its worker restarts in [#4043](https://github.com/agent-of-empires/agent-of-empires/pull/4043) by [@cwrau](https://github.com/cwrau) ([`63f84bd`](https://github.com/agent-of-empires/agent-of-empires/commit/63f84bdcc225e567e1a504500055b1ba9a2c23af))
- **acp:** Re-assert a session's persisted model after every handshake so a pick survives worker respawn in [#4065](https://github.com/agent-of-empires/agent-of-empires/pull/4065) by [@bcstrawn](https://github.com/bcstrawn) ([`fd6f91b`](https://github.com/agent-of-empires/agent-of-empires/commit/fd6f91b34b4aee5e56d7af4076689360e71527af))
- **web:** Render attachment images through authenticated fetch in [#4067](https://github.com/agent-of-empires/agent-of-empires/pull/4067) by [@cwrau](https://github.com/cwrau) ([`6c8d552`](https://github.com/agent-of-empires/agent-of-empires/commit/6c8d55271682ff0cdc8199d372901a0343abd794))
- **server:** Drop disk reloads that predate an in-memory session row change in [#4069](https://github.com/agent-of-empires/agent-of-empires/pull/4069) by [@njbrake](https://github.com/njbrake) ([`17126e9`](https://github.com/agent-of-empires/agent-of-empires/commit/17126e921ea16aa41e250f86e083ace51978378c))
- **hooks:** Name the config file a failing hook came from in [#4063](https://github.com/agent-of-empires/agent-of-empires/pull/4063) by [@klubrake](https://github.com/klubrake) ([`f011f91`](https://github.com/agent-of-empires/agent-of-empires/commit/f011f912dcba179e1579ce03102f7a47c7ff4dc8))
- **web:** Use the Trash2 icon for the Empty Trash button in [#4059](https://github.com/agent-of-empires/agent-of-empires/pull/4059) by [@jerome-benoit](https://github.com/jerome-benoit) ([`b4b42d2`](https://github.com/agent-of-empires/agent-of-empires/commit/b4b42d21a5bea36711d472a68b3629c367c6bc54))
- **omp:** Accept cwdstat breadcrumb extras in [#4058](https://github.com/agent-of-empires/agent-of-empires/pull/4058) by [@jerome-benoit](https://github.com/jerome-benoit) ([`ca61b8c`](https://github.com/agent-of-empires/agent-of-empires/commit/ca61b8cd66c19dcbe6e4f0d4c22181448652a375))
- **web:** Stop plugin row badge link clicks bubbling to session row in [#4078](https://github.com/agent-of-empires/agent-of-empires/pull/4078) by [@cwrau](https://github.com/cwrau) ([`0747339`](https://github.com/agent-of-empires/agent-of-empires/commit/0747339c25f63bc3896ae52f287c61bade186d68))
- Carry a model pick made during a respawn window in [#4071](https://github.com/agent-of-empires/agent-of-empires/pull/4071) by [@bcstrawn](https://github.com/bcstrawn) ([`43d42cc`](https://github.com/agent-of-empires/agent-of-empires/commit/43d42cc6bdea9ec559f1662a1c13babd603785d2))
- Do not carry a model across an agent switch, and persist the one that is in [#4077](https://github.com/agent-of-empires/agent-of-empires/pull/4077) by [@bcstrawn](https://github.com/bcstrawn) ([`a7871aa`](https://github.com/agent-of-empires/agent-of-empires/commit/a7871aa70db6912054d7b458ad4034613fe75990))
- **web:** Stack plugin pane columns on narrow viewports in [#4083](https://github.com/agent-of-empires/agent-of-empires/pull/4083) by [@cwrau](https://github.com/cwrau) ([`22c7bfe`](https://github.com/agent-of-empires/agent-of-empires/commit/22c7bfedc64ed552770aea766c0f3488431924c8))
- Send a prompt into a rate-limit park instead of queueing it in [#4079](https://github.com/agent-of-empires/agent-of-empires/pull/4079) by [@bcstrawn](https://github.com/bcstrawn) ([`b31bd09`](https://github.com/agent-of-empires/agent-of-empires/commit/b31bd0947e737da60d661af1485de82bc1d91c92))
- **web:** Target the row's sessions for sidebar stop, start, and delete in [#4084](https://github.com/agent-of-empires/agent-of-empires/pull/4084) by [@njbrake](https://github.com/njbrake) ([`90503bc`](https://github.com/agent-of-empires/agent-of-empires/commit/90503bc88a7d8c595bf0ec47612569e6831588c2))
- **web:** Show a compact usage hint on mobile in [#3980](https://github.com/agent-of-empires/agent-of-empires/pull/3980) by [@njbrake](https://github.com/njbrake) ([`79b5ad4`](https://github.com/agent-of-empires/agent-of-empires/commit/79b5ad46f9f6101c259e7e7e7102003297a81476))
- **cli:** Let aoe send reach ACP/structured-view sessions in [#4081](https://github.com/agent-of-empires/agent-of-empires/pull/4081) by [@cwrau](https://github.com/cwrau) ([`6809948`](https://github.com/agent-of-empires/agent-of-empires/commit/6809948ac20ab3f00cc6ea0c6f246afefaed8720))
- Keep a worktree another session still uses on permanent delete in [#4095](https://github.com/agent-of-empires/agent-of-empires/pull/4095) by [@njbrake](https://github.com/njbrake) ([`70a474c`](https://github.com/agent-of-empires/agent-of-empires/commit/70a474cb6a42bb12e90c959f49b8f9d0e203104a))
- Keep Pi transcript paths durable across reboots in [#4072](https://github.com/agent-of-empires/agent-of-empires/pull/4072) by [@anpr](https://github.com/anpr) ([`ccbe389`](https://github.com/agent-of-empires/agent-of-empires/commit/ccbe389b80b9a698bd426868a3a04586c9502545))
- **session:** Bind managed conversations to native execution context in [#3938](https://github.com/agent-of-empires/agent-of-empires/pull/3938) by [@jerome-benoit](https://github.com/jerome-benoit) ([`290d1b0`](https://github.com/agent-of-empires/agent-of-empires/commit/290d1b0f729745b6349013a7052a6de8ce9a9fe1))
- **acp:** Refresh codex adapter for gpt-6 models in [#4096](https://github.com/agent-of-empires/agent-of-empires/pull/4096) by [@NicoCastillo](https://github.com/NicoCastillo) ([`b1ab283`](https://github.com/agent-of-empires/agent-of-empires/commit/b1ab2836ad7e0a43d3d0a0bbfb1fef0a34d72cb4))
- **acp:** Refresh claude adapter for opus 5.5 in [#4097](https://github.com/agent-of-empires/agent-of-empires/pull/4097) by [@NicoCastillo](https://github.com/NicoCastillo) ([`eb0153c`](https://github.com/agent-of-empires/agent-of-empires/commit/eb0153c0ba7ebcfeaebf0487fc596c7237a53f19))
- **acp:** Resolve a local prompt only after its preceding updates apply in [#4103](https://github.com/agent-of-empires/agent-of-empires/pull/4103) by [@njbrake](https://github.com/njbrake) ([`32d7222`](https://github.com/agent-of-empires/agent-of-empires/commit/32d7222313a912cfd4c6c97bb8c43630b875faa0))


### Features

- **web:** Number the file pane's lines via the shared renderer in [#4008](https://github.com/agent-of-empires/agent-of-empires/pull/4008) by [@matthewpwatkins](https://github.com/matthewpwatkins) ([`3c2d198`](https://github.com/agent-of-empires/agent-of-empires/commit/3c2d1980c7d047031d96ec474fede9f7a72e1dde))
- **web:** Open a plain New session on the last launched project in [#4022](https://github.com/agent-of-empires/agent-of-empires/pull/4022) by [@bcstrawn](https://github.com/bcstrawn) ([`8a0518f`](https://github.com/agent-of-empires/agent-of-empires/commit/8a0518f60a087fa48c0e3d6883edeeb8756bf80c))
- **web:** System stats in web dashboard in [#4014](https://github.com/agent-of-empires/agent-of-empires/pull/4014) by [@matthewpwatkins](https://github.com/matthewpwatkins) ([`f1000c1`](https://github.com/agent-of-empires/agent-of-empires/commit/f1000c1919dddeb3bdb410a46cb4d12ee6cedcb6))
- **acp:** Resume background-agent tracking across daemon restart in [#4029](https://github.com/agent-of-empires/agent-of-empires/pull/4029) by [@Istar-Eldritch](https://github.com/Istar-Eldritch) ([`9c2bff5`](https://github.com/agent-of-empires/agent-of-empires/commit/9c2bff5bd3d3f82f03783575b33e625b626d38dc))
- **session:** Carry the conversation when a swap changes only the account in [#4031](https://github.com/agent-of-empires/agent-of-empires/pull/4031) by [@njbrake](https://github.com/njbrake) ([`1cac51d`](https://github.com/agent-of-empires/agent-of-empires/commit/1cac51d8f025a79e58390967a0ffcb87d86509a9))
- **session:** Manual Auto-name now regenerates over any current title in [#4038](https://github.com/agent-of-empires/agent-of-empires/pull/4038) by [@cwrau](https://github.com/cwrau) ([`0f23bf9`](https://github.com/agent-of-empires/agent-of-empires/commit/0f23bf99062c94e0ce80590d4a0c6c1351e1108d))
- Extensible per-project setting overrides (worktree default, smart rename) in [#4040](https://github.com/agent-of-empires/agent-of-empires/pull/4040) by [@cwrau](https://github.com/cwrau) ([`6c32cba`](https://github.com/agent-of-empires/agent-of-empires/commit/6c32cba1e3081bbb83da31133855fa29273b9a9b))
- **acp:** Add a default view setting for new sessions in [#4025](https://github.com/agent-of-empires/agent-of-empires/pull/4025) by [@matthewpwatkins](https://github.com/matthewpwatkins) ([`46e99e7`](https://github.com/agent-of-empires/agent-of-empires/commit/46e99e716a6dca3522100a3fefdabdcab211ae05))
- **tui:** Make session sidebar position configurable in [#4062](https://github.com/agent-of-empires/agent-of-empires/pull/4062) by [@a81x](https://github.com/a81x) ([`ec34932`](https://github.com/agent-of-empires/agent-of-empires/commit/ec34932bda731b5748f25a1bfd8a544373602fca))



### New Contributors

- [@NicoCastillo](https://github.com/NicoCastillo) made their first contribution in [#4097](https://github.com/agent-of-empires/agent-of-empires/pull/4097)
- [@anpr](https://github.com/anpr) made their first contribution in [#4072](https://github.com/agent-of-empires/agent-of-empires/pull/4072)
- [@a81x](https://github.com/a81x) made their first contribution in [#4062](https://github.com/agent-of-empires/agent-of-empires/pull/4062)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.16.1...v1.17.0
## [1.16.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.16.1) - 2026-09-17



### Bug Fixes

- **tests:** Remove three sources of cross-test interference in [#3864](https://github.com/agent-of-empires/agent-of-empires/pull/3864) by [@njbrake](https://github.com/njbrake) ([`76f00fa`](https://github.com/agent-of-empires/agent-of-empires/commit/76f00fa04579afbae38462d855d13ff1816ac162))
- **tui:** Keep short lead segments whole in profile short codes in [#3876](https://github.com/agent-of-empires/agent-of-empires/pull/3876) by [@jerome-benoit](https://github.com/jerome-benoit) ([`79ab4e4`](https://github.com/agent-of-empires/agent-of-empires/commit/79ab4e4074f03125ec46e01d559af75fcf3eba8b))
- **tmux:** Bound the agent-availability memo and make the contract mutation-sensitive in [#3874](https://github.com/agent-of-empires/agent-of-empires/pull/3874) by [@jerome-benoit](https://github.com/jerome-benoit) ([`bc7ab08`](https://github.com/agent-of-empires/agent-of-empires/commit/bc7ab08d366e4df15a28841f1ecc781f394e3849))
- **web:** Stop leaking intermediate Korean IME syllables to the PTY in [#3692](https://github.com/agent-of-empires/agent-of-empires/pull/3692) by [@orientpine](https://github.com/orientpine) ([`ba4e5bc`](https://github.com/agent-of-empires/agent-of-empires/commit/ba4e5bcd27a6197a7041cebfeac0f76b40858799))
- **session:** Reap session-id pollers whose tmux session is gone in [#3872](https://github.com/agent-of-empires/agent-of-empires/pull/3872) by [@jerome-benoit](https://github.com/jerome-benoit) ([`2a98f91`](https://github.com/agent-of-empires/agent-of-empires/commit/2a98f919766b767d29045f3bb2d6ef2147ce8fb5))
- **tui:** Keep structured paste drafts per target and consume them on drain in [#3868](https://github.com/agent-of-empires/agent-of-empires/pull/3868) by [@jerome-benoit](https://github.com/jerome-benoit) ([`1d49a94`](https://github.com/agent-of-empires/agent-of-empires/commit/1d49a9422bb8f4012c7e950f7c4de82422f8b3d1))
- **tui:** Resolve open review findings on structured approvals in [#3867](https://github.com/agent-of-empires/agent-of-empires/pull/3867) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e001080`](https://github.com/agent-of-empires/agent-of-empires/commit/e001080ed817dbb28a6aa5ed1730a9bf4024911d))
- **tmux:** Detect OMP activity above multiline drafts in [#3788](https://github.com/agent-of-empires/agent-of-empires/pull/3788) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3dfd09f`](https://github.com/agent-of-empires/agent-of-empires/commit/3dfd09fd0b260b8bbbb05f1e3c452239ad99bd68))
- **tui:** Measure cell widths the way the renderer does in [#3883](https://github.com/agent-of-empires/agent-of-empires/pull/3883) by [@njbrake](https://github.com/njbrake) ([`3ca14eb`](https://github.com/agent-of-empires/agent-of-empires/commit/3ca14eb8e9764dad89bb569af60b23042993bf8a))
- **acp:** Restore the narrow stale-session fingerprints in [#3882](https://github.com/agent-of-empires/agent-of-empires/pull/3882) by [@jerome-benoit](https://github.com/jerome-benoit) ([`f89f1b7`](https://github.com/agent-of-empires/agent-of-empires/commit/f89f1b719a3a1cec36a643ad3a1d456836ab5712))
- **session:** Seed the session-id poller only from a live agent pane in [#3884](https://github.com/agent-of-empires/agent-of-empires/pull/3884) by [@njbrake](https://github.com/njbrake) ([`d208eff`](https://github.com/agent-of-empires/agent-of-empires/commit/d208effb4571802edcd6e1925fcf3cba80446b48))
- **tui:** Align remote-home columns by the metric that places spans in [#3887](https://github.com/agent-of-empires/agent-of-empires/pull/3887) by [@njbrake](https://github.com/njbrake) ([`23f2c1e`](https://github.com/agent-of-empires/agent-of-empires/commit/23f2c1e0e06a3cf117618e3e36b2fe4b733a0fc6))
- **server:** Scope the list_sessions resolver counter to AppState in [#3892](https://github.com/agent-of-empires/agent-of-empires/pull/3892) by [@njbrake](https://github.com/njbrake) ([`1284397`](https://github.com/agent-of-empires/agent-of-empires/commit/1284397a88e495bccddf985972a795bad6079d45))
- **tmux:** Record each session's kind on the session itself in [#3894](https://github.com/agent-of-empires/agent-of-empires/pull/3894) by [@njbrake](https://github.com/njbrake) ([`2eab078`](https://github.com/agent-of-empires/agent-of-empires/commit/2eab078b9e11b2b88dd23c76b8851aa649fa0870))
- **web:** Render OSC 8 hyperlinks instead of leaking their escape bytes in [#3869](https://github.com/agent-of-empires/agent-of-empires/pull/3869) by [@matthewpwatkins](https://github.com/matthewpwatkins) ([`4db652f`](https://github.com/agent-of-empires/agent-of-empires/commit/4db652f55158c482019bc8aca16bc5267785cee5))
- **web:** Clear the local IME shadow when a paste bypasses the textarea in [#3895](https://github.com/agent-of-empires/agent-of-empires/pull/3895) by [@njbrake](https://github.com/njbrake) ([`fbb5bd4`](https://github.com/agent-of-empires/agent-of-empires/commit/fbb5bd4c67f38738d1acd98b61a04c93bfcfee07))
- **acp:** Keep unsupported session features out of stale recovery in [#3904](https://github.com/agent-of-empires/agent-of-empires/pull/3904) by [@jerome-benoit](https://github.com/jerome-benoit) ([`2e8599f`](https://github.com/agent-of-empires/agent-of-empires/commit/2e8599f8620e335cfc3a142cbb7ab87cb04613a5))
- **tmux:** Refuse ambiguous live agent poller seeds in [#3905](https://github.com/agent-of-empires/agent-of-empires/pull/3905) by [@jerome-benoit](https://github.com/jerome-benoit) ([`5441daa`](https://github.com/agent-of-empires/agent-of-empires/commit/5441daa4f70ac46d399db4a81af5b2901200a6d2))
- **tui:** Drain drafts only for the requested session in [#3906](https://github.com/agent-of-empires/agent-of-empires/pull/3906) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3d8a816`](https://github.com/agent-of-empires/agent-of-empires/commit/3d8a816480dfb804c60ae37b2c3610a7a517dff1))
- **tui:** Align diagnostic titles with paragraph rendering in [#3907](https://github.com/agent-of-empires/agent-of-empires/pull/3907) by [@jerome-benoit](https://github.com/jerome-benoit) ([`564f500`](https://github.com/agent-of-empires/agent-of-empires/commit/564f500563997347a66006a1cd4433ba59291911))
- **acp:** Ignore whitespace-only configured model pins in [#3903](https://github.com/agent-of-empires/agent-of-empires/pull/3903) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9283dc4`](https://github.com/agent-of-empires/agent-of-empires/commit/9283dc49b6de666eefac9e8fc4a7ba4ecc0dd222))
- **web:** Keep IME edits on the active terminal surface in [#3893](https://github.com/agent-of-empires/agent-of-empires/pull/3893) by [@jerome-benoit](https://github.com/jerome-benoit) ([`fafbd95`](https://github.com/agent-of-empires/agent-of-empires/commit/fafbd950dd71cba264be2494b4fad3e37f8e6283))
- **tui:** Keep approval context visible with long labels in [#3908](https://github.com/agent-of-empires/agent-of-empires/pull/3908) by [@jerome-benoit](https://github.com/jerome-benoit) ([`0020099`](https://github.com/agent-of-empires/agent-of-empires/commit/00200992298cd7f40bb99a825f0bf85906fa42b0))
- **tmux:** Bound agent probes and verify queued callers in [#3909](https://github.com/agent-of-empires/agent-of-empires/pull/3909) by [@jerome-benoit](https://github.com/jerome-benoit) ([`413be53`](https://github.com/agent-of-empires/agent-of-empires/commit/413be53ba889f392c77e7cd90a34bfc90d1703d1))
- Preserve Prime root session identity in [#3776](https://github.com/agent-of-empires/agent-of-empires/pull/3776) by [@jerome-benoit](https://github.com/jerome-benoit) ([`b438e91`](https://github.com/agent-of-empires/agent-of-empires/commit/b438e91d097bbce8828631595be5bfc3b96dc57b))
- **web:** Render every theme's code pane in its own Shiki palette in [#3629](https://github.com/agent-of-empires/agent-of-empires/pull/3629) by [@matthewpwatkins](https://github.com/matthewpwatkins) ([`004ea02`](https://github.com/agent-of-empires/agent-of-empires/commit/004ea0299628defe16edbe278cb49bfc7485f34c))
- **test:** Compare the Prime root publication against a canonical store in [#3919](https://github.com/agent-of-empires/agent-of-empires/pull/3919) by [@njbrake](https://github.com/njbrake) ([`f86120d`](https://github.com/agent-of-empires/agent-of-empires/commit/f86120da87577eecf43ef8ecd54287678de9cc32))
- **web:** Frame the open session's sidebar row in the theme accent in [#3917](https://github.com/agent-of-empires/agent-of-empires/pull/3917) by [@njbrake](https://github.com/njbrake) ([`5d0f79e`](https://github.com/agent-of-empires/agent-of-empires/commit/5d0f79e4f72f7cba4adcd845b718b503c4fb739b))
- **web:** Let terminal link clicks reach the anchor in [#3921](https://github.com/agent-of-empires/agent-of-empires/pull/3921) by [@njbrake](https://github.com/njbrake) ([`4d5b493`](https://github.com/agent-of-empires/agent-of-empires/commit/4d5b493c38e037dda32a4ab2d822391f3de2e012))
- **test:** Write terminal test fixtures from a child shell in [#3951](https://github.com/agent-of-empires/agent-of-empires/pull/3951) by [@njbrake](https://github.com/njbrake) ([`da613a1`](https://github.com/agent-of-empires/agent-of-empires/commit/da613a11fbc83f20ffdad2407d0ea9fcd7ef9a95))
- **hooks:** Report read-only agent settings once, not on every launch in [#3930](https://github.com/agent-of-empires/agent-of-empires/pull/3930) by [@blueagledev](https://github.com/blueagledev) ([`7fa50ce`](https://github.com/agent-of-empires/agent-of-empires/commit/7fa50cebe679ff19fa601299719d8fb8cce6a657))
- **ci:** Verify the Nix archive before installing in [#3954](https://github.com/agent-of-empires/agent-of-empires/pull/3954) by [@njbrake](https://github.com/njbrake) ([`5d4fbb7`](https://github.com/agent-of-empires/agent-of-empires/commit/5d4fbb7126b67a92dbf9d4767faf63b66f2861c5))
- Preserve aoe-agent clear boundaries across restarts in [#3935](https://github.com/agent-of-empires/agent-of-empires/pull/3935) by [@jerome-benoit](https://github.com/jerome-benoit) ([`469132f`](https://github.com/agent-of-empires/agent-of-empires/commit/469132f5c136fe23ed1425d6ae40b14781b795c9))
- **deps:** Bump rustls to 0.23.45 for RUSTSEC-2026-0285 in [#3960](https://github.com/agent-of-empires/agent-of-empires/pull/3960) by [@njbrake](https://github.com/njbrake) ([`4a67791`](https://github.com/agent-of-empires/agent-of-empires/commit/4a67791ef9477b1b13332a07065aaa4267ddc357))
- **tests:** Replace wall-clock readiness waits with causal synchronization in [#3807](https://github.com/agent-of-empires/agent-of-empires/pull/3807) by [@jerome-benoit](https://github.com/jerome-benoit) ([`d7baaed`](https://github.com/agent-of-empires/agent-of-empires/commit/d7baaedb0ac05fe5ba6e0fd46f115389743cd099))
- **sandbox:** Recreate the container when a restart swaps the tool in [#3964](https://github.com/agent-of-empires/agent-of-empires/pull/3964) by [@njbrake](https://github.com/njbrake) ([`770d0d5`](https://github.com/agent-of-empires/agent-of-empires/commit/770d0d5c8c1d69e8a75983bd756cd0f2c6181c93))
- **migrations:** Stop re-running v027 for archived-only backlogs in [#3971](https://github.com/agent-of-empires/agent-of-empires/pull/3971) by [@njbrake](https://github.com/njbrake) ([`e9fb6bc`](https://github.com/agent-of-empires/agent-of-empires/commit/e9fb6bc4d0bfabbc77bc92a7c221fe1a6dbd228c))
- **status:** Keep Claude's waiting hook when the question scrolls away in [#3963](https://github.com/agent-of-empires/agent-of-empires/pull/3963) by [@njbrake](https://github.com/njbrake) ([`99c3e35`](https://github.com/agent-of-empires/agent-of-empires/commit/99c3e356f1015049eca764e4fba069effde424e7))
- **cli:** Use the command profile when gating worktree edits in [#3965](https://github.com/agent-of-empires/agent-of-empires/pull/3965) by [@njbrake](https://github.com/njbrake) ([`a4ae970`](https://github.com/agent-of-empires/agent-of-empires/commit/a4ae9702654168e8df8d1f536d616bfdef7d5c44))
- Report ACP context reset when native resume is unavailable in [#3936](https://github.com/agent-of-empires/agent-of-empires/pull/3936) by [@jerome-benoit](https://github.com/jerome-benoit) ([`080d9fb`](https://github.com/agent-of-empires/agent-of-empires/commit/080d9fbf094e5c5053513f018f531fde079ad24e))
- **sandbox:** Discard the swapped tool's container only after owning the restart in [#3975](https://github.com/agent-of-empires/agent-of-empires/pull/3975) by [@njbrake](https://github.com/njbrake) ([`f5337af`](https://github.com/agent-of-empires/agent-of-empires/commit/f5337af43bfb1b5801483c364764a16b36d0a337))
- **tests:** Send Escape as CSI-u so the e2e input fence survives in [#3977](https://github.com/agent-of-empires/agent-of-empires/pull/3977) by [@njbrake](https://github.com/njbrake) ([`507b238`](https://github.com/agent-of-empires/agent-of-empires/commit/507b238670948b1b41bd099f0e52bbc8c16dea0c))
- **config:** Deny repo config for sandbox env and worktree placement in [#3982](https://github.com/agent-of-empires/agent-of-empires/pull/3982) by [@njbrake](https://github.com/njbrake) ([`6115c89`](https://github.com/agent-of-empires/agent-of-empires/commit/6115c89ccc45c7d1a7654c4931f4192655cec4e3))
- **tests:** Use a project-picker filter no tempdir name can match in [#3979](https://github.com/agent-of-empires/agent-of-empires/pull/3979) by [@njbrake](https://github.com/njbrake) ([`b7889be`](https://github.com/agent-of-empires/agent-of-empires/commit/b7889be841e856fff057603347047aa70dba5e97))
- **tui:** Cycle through all idle sessions with w in [#3986](https://github.com/agent-of-empires/agent-of-empires/pull/3986) by [@athal7](https://github.com/athal7) ([`5c1003a`](https://github.com/agent-of-empires/agent-of-empires/commit/5c1003ae2da1dd192edb421a377062bba1da0a04))
- **plugin:** Restart the worker after a plugin update in [#3983](https://github.com/agent-of-empires/agent-of-empires/pull/3983) by [@njbrake](https://github.com/njbrake) ([`87b2dbe`](https://github.com/agent-of-empires/agent-of-empires/commit/87b2dbe3f22f07bd59963eda27e401cc5d78cbb6))
- **hooks:** Ignore session-id hooks from nested agent processes in [#3984](https://github.com/agent-of-empires/agent-of-empires/pull/3984) by [@njbrake](https://github.com/njbrake) ([`74efb76`](https://github.com/agent-of-empires/agent-of-empires/commit/74efb7632264bd4b7c954c58db1d9c728bb90e98))
- **sandbox:** Recreate a reused container built for a different tool in [#3987](https://github.com/agent-of-empires/agent-of-empires/pull/3987) by [@njbrake](https://github.com/njbrake) ([`8c8a3f6`](https://github.com/agent-of-empires/agent-of-empires/commit/8c8a3f61b59238c166fd06b5a759513ead4a3d1d))
- **sandbox:** Close the gaps in tool-mismatch container recreation in [#3989](https://github.com/agent-of-empires/agent-of-empires/pull/3989) by [@njbrake](https://github.com/njbrake) ([`71a3733`](https://github.com/agent-of-empires/agent-of-empires/commit/71a373342100bf4205388a129284bad543de03c1))
- **sandbox:** Reload the session before deciding to reuse its container in [#3992](https://github.com/agent-of-empires/agent-of-empires/pull/3992) by [@njbrake](https://github.com/njbrake) ([`5e79db4`](https://github.com/agent-of-empires/agent-of-empires/commit/5e79db473deab01c598bf0efbe3e2bfd5c4f1967))
- Six quick-win fixes (#3810, #3630, #3702, #3472, #3731, #3968) in [#3991](https://github.com/agent-of-empires/agent-of-empires/pull/3991) by [@njbrake](https://github.com/njbrake) ([`206d94c`](https://github.com/agent-of-empires/agent-of-empires/commit/206d94c3ebbaf1e0046d2b8b18219c184b081630))
- Stop two flaky live Playwright tests on main in [#3997](https://github.com/agent-of-empires/agent-of-empires/pull/3997) by [@njbrake](https://github.com/njbrake) ([`8e6159b`](https://github.com/agent-of-empires/agent-of-empires/commit/8e6159b8bc98f6345fbeafdcfde6bf117cd03cfe))
- **web:** Open a structured session on its whole last turn in [#3996](https://github.com/agent-of-empires/agent-of-empires/pull/3996) by [@bcstrawn](https://github.com/bcstrawn) ([`2562d03`](https://github.com/agent-of-empires/agent-of-empires/commit/2562d03d40337e7fbe8b1407437d21fe0794052d))
- **web:** Re-engage stick-to-bottom when a prompt is submitted in [#3995](https://github.com/agent-of-empires/agent-of-empires/pull/3995) by [@bcstrawn](https://github.com/bcstrawn) ([`525b4c3`](https://github.com/agent-of-empires/agent-of-empires/commit/525b4c32b3658359a87560ffea5e645fbe5bed53))
- **web:** Clear stale highlighted HTML when a reused snippet fails to resolve in [#3974](https://github.com/agent-of-empires/agent-of-empires/pull/3974) by [@matthewpwatkins](https://github.com/matthewpwatkins) ([`be6f612`](https://github.com/agent-of-empires/agent-of-empires/commit/be6f612705ed816c0f980838cd8204b55c1578e1))
- **acp:** Keep session status lit while a background sub-agent runs in [#3926](https://github.com/agent-of-empires/agent-of-empires/pull/3926) by [@Istar-Eldritch](https://github.com/Istar-Eldritch) ([`d17fd0f`](https://github.com/agent-of-empires/agent-of-empires/commit/d17fd0f345addbed795ec8d137bb0b1236b109a8))
- **web:** Restore the hidden diff on the highlight components, and guard them in [#4007](https://github.com/agent-of-empires/agent-of-empires/pull/4007) by [@matthewpwatkins](https://github.com/matthewpwatkins) ([`1ee9803`](https://github.com/agent-of-empires/agent-of-empires/commit/1ee980357660b668ca3f0526b042e59f4f40da74))
- Fence ACP events and callbacks by native session identity in [#3937](https://github.com/agent-of-empires/agent-of-empires/pull/3937) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9e471e3`](https://github.com/agent-of-empires/agent-of-empires/commit/9e471e30ad3d48ac84b963440effd2eb8e889b1e))
- **acp:** Hold post-load replay suppression until the replay drains in [#4020](https://github.com/agent-of-empires/agent-of-empires/pull/4020) by [@njbrake](https://github.com/njbrake) ([`589bac3`](https://github.com/agent-of-empires/agent-of-empires/commit/589bac33713c95dd8d046ad50f99869fd5c40d64))
- **acp:** Keep the replay barrier off the SDK handler chain in [#4024](https://github.com/agent-of-empires/agent-of-empires/pull/4024) by [@njbrake](https://github.com/njbrake) ([`dbfc069`](https://github.com/agent-of-empires/agent-of-empires/commit/dbfc0697aed3c3971aed928e119b95e82ac2c4b4))


### Features

- **acp:** Pin a structured-view model per agent and enforce it at session creation in [#3683](https://github.com/agent-of-empires/agent-of-empires/pull/3683) by [@BTForIT](https://github.com/BTForIT) ([`9cc9985`](https://github.com/agent-of-empires/agent-of-empires/commit/9cc99859c1fe5469074ca31f44e72967186c3be3))
- **web:** Surface context resume availability in [#3752](https://github.com/agent-of-empires/agent-of-empires/pull/3752) by [@jerome-benoit](https://github.com/jerome-benoit) ([`4b56cbe`](https://github.com/agent-of-empires/agent-of-empires/commit/4b56cbe9ce3205b54a75cf028b0b4d4201244640))
- **cli:** Rename session branches without moving worktrees in [#3911](https://github.com/agent-of-empires/agent-of-empires/pull/3911) by [@oloflarsson](https://github.com/oloflarsson) ([`ebd0544`](https://github.com/agent-of-empires/agent-of-empires/commit/ebd054425babc854aa7ef5bf2bf42ae276e1f69c))
- **tui:** Name the host terminal tab after the selected session in [#3927](https://github.com/agent-of-empires/agent-of-empires/pull/3927) by [@csy20](https://github.com/csy20) ([`bdf21c2`](https://github.com/agent-of-empires/agent-of-empires/commit/bdf21c256673c10cdf8e548a6a652b1bedf621cb))



### New Contributors

- [@matthewpwatkins](https://github.com/matthewpwatkins) made their first contribution in [#4007](https://github.com/agent-of-empires/agent-of-empires/pull/4007)
- [@bcstrawn](https://github.com/bcstrawn) made their first contribution in [#3995](https://github.com/agent-of-empires/agent-of-empires/pull/3995)
- [@csy20](https://github.com/csy20) made their first contribution in [#3927](https://github.com/agent-of-empires/agent-of-empires/pull/3927)
- [@oloflarsson](https://github.com/oloflarsson) made their first contribution in [#3911](https://github.com/agent-of-empires/agent-of-empires/pull/3911)
- [@orientpine](https://github.com/orientpine) made their first contribution in [#3692](https://github.com/agent-of-empires/agent-of-empires/pull/3692)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.16.0...v1.16.1
## [1.16.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.16.0) - 2026-09-10



### Bug Fixes

- **session:** Resolve a custom agent's built-in before capture and resume in [#3715](https://github.com/agent-of-empires/agent-of-empires/pull/3715) by [@njbrake](https://github.com/njbrake) ([`598387a`](https://github.com/agent-of-empires/agent-of-empires/commit/598387abbafe1280fed88f7b96ee0004175e7045))
- **acp:** Reject out-of-range ACP wakeup delays without panicking in [#3720](https://github.com/agent-of-empires/agent-of-empires/pull/3720) by [@njbrake](https://github.com/njbrake) ([`4de70f6`](https://github.com/agent-of-empires/agent-of-empires/commit/4de70f66e42c62c9e66bc65032e1ed52b7346685))
- **acp:** Keep snake_case identifiers in plan titles in [#3725](https://github.com/agent-of-empires/agent-of-empires/pull/3725) by [@njbrake](https://github.com/njbrake) ([`6e22805`](https://github.com/agent-of-empires/agent-of-empires/commit/6e2280500c1374eb0486352695e382558f1719cb))
- **tui:** Reject preview drag start below rendered content in [#3726](https://github.com/agent-of-empires/agent-of-empires/pull/3726) by [@njbrake](https://github.com/njbrake) ([`16576ad`](https://github.com/agent-of-empires/agent-of-empires/commit/16576ada41098c77b676fb575c82a0c81764d0da))
- **plugin:** Check session ownership before prompt disposition in [#3728](https://github.com/agent-of-empires/agent-of-empires/pull/3728) by [@njbrake](https://github.com/njbrake) ([`e6a8a9b`](https://github.com/agent-of-empires/agent-of-empires/commit/e6a8a9b538313ba0a392fb43faf5a10d4bb69cb1))
- **serve:** Clear rotated tokens on the configured grace period in [#3722](https://github.com/agent-of-empires/agent-of-empires/pull/3722) by [@njbrake](https://github.com/njbrake) ([`1a4ec65`](https://github.com/agent-of-empires/agent-of-empires/commit/1a4ec6578d06222de6f37a00bc91ef9fc26cda1c))
- **tests:** Isolate host state the live harness's suffix rule misses in [#3719](https://github.com/agent-of-empires/agent-of-empires/pull/3719) by [@njbrake](https://github.com/njbrake) ([`5ef1add`](https://github.com/agent-of-empires/agent-of-empires/commit/5ef1adda9d42c2a7eb75a11148c15bfd57ccd594))
- **server:** Stop background drains recreating a deleted session's prompt lock in [#3724](https://github.com/agent-of-empires/agent-of-empires/pull/3724) by [@njbrake](https://github.com/njbrake) ([`7082dd2`](https://github.com/agent-of-empires/agent-of-empires/commit/7082dd2197b186dd2fb32e0f43de91f147666b1d))
- **serve:** Arm the shutdown deadline before reaping plugin workers in [#3721](https://github.com/agent-of-empires/agent-of-empires/pull/3721) by [@njbrake](https://github.com/njbrake) ([`9d3f505`](https://github.com/agent-of-empires/agent-of-empires/commit/9d3f5050e95142e2f76adeaeacdddf0c96f6fb70))
- **hooks:** Read sandbox trust files through one O_NOFOLLOW descriptor in [#3723](https://github.com/agent-of-empires/agent-of-empires/pull/3723) by [@njbrake](https://github.com/njbrake) ([`2fcbba1`](https://github.com/agent-of-empires/agent-of-empires/commit/2fcbba161f8e712bffbe2fe4ebaa36d520f47c9f))
- Honor CLAUDE_CONFIG_DIR for Claude MCP config in [#3699](https://github.com/agent-of-empires/agent-of-empires/pull/3699) by [@staccDOTsol](https://github.com/staccDOTsol) ([`1e1ef1e`](https://github.com/agent-of-empires/agent-of-empires/commit/1e1ef1e187feeaf2f8c89e7e45ecd7bf01807827))
- **acp:** Cap rate-limit auto-resume redeliveries in [#3693](https://github.com/agent-of-empires/agent-of-empires/pull/3693) by [@atirna](https://github.com/atirna) ([`df59182`](https://github.com/agent-of-empires/agent-of-empires/commit/df591825f283f8858b90405e52c727fe01704b8c))
- **sandbox:** Harden repo-scoped sandbox config in [#3679](https://github.com/agent-of-empires/agent-of-empires/pull/3679) by [@unbrice](https://github.com/unbrice) ([`52abbdf`](https://github.com/agent-of-empires/agent-of-empires/commit/52abbdf8013f09dcd76d90f62dcf0fae7d68c48c))
- **acp:** Classify aoe-agent task calls as think and drop AOE_AGENT's false claude claims in [#3533](https://github.com/agent-of-empires/agent-of-empires/pull/3533) by [@Seluj78](https://github.com/Seluj78) ([`92d9a50`](https://github.com/agent-of-empires/agent-of-empires/commit/92d9a505c5d5b069ed418299b75874b47caf1dae))
- **tmux:** Prevent detach hint truncation in [#3727](https://github.com/agent-of-empires/agent-of-empires/pull/3727) by [@stable-release](https://github.com/stable-release) ([`7e7e8b3`](https://github.com/agent-of-empires/agent-of-empires/commit/7e7e8b386f55efd7c008a5c4f2cae788d508bc59))
- **sandbox:** Quote container terminal workdir, harden shell resolution in [#3732](https://github.com/agent-of-empires/agent-of-empires/pull/3732) by [@jerome-benoit](https://github.com/jerome-benoit) ([`7b1f2fd`](https://github.com/agent-of-empires/agent-of-empires/commit/7b1f2fdb4b6cc2aa3d0376ca2b602afdeaadb32e))
- **tmux:** Refresh @aoe_title when a session is renamed in [#3744](https://github.com/agent-of-empires/agent-of-empires/pull/3744) by [@njbrake](https://github.com/njbrake) ([`0609e47`](https://github.com/agent-of-empires/agent-of-empires/commit/0609e47f307ad3d3b89dead14a86ffbcaeb1de1d))
- **session:** Require authoritative native resume identity in [#3678](https://github.com/agent-of-empires/agent-of-empires/pull/3678) by [@jerome-benoit](https://github.com/jerome-benoit) ([`b2569c7`](https://github.com/agent-of-empires/agent-of-empires/commit/b2569c75e796eb470349f4e6d3043081c6099f85))
- Unbreak the macOS build and repair two failing checks in [#3750](https://github.com/agent-of-empires/agent-of-empires/pull/3750) by [@njbrake](https://github.com/njbrake) ([`74d87e6`](https://github.com/agent-of-empires/agent-of-empires/commit/74d87e640664e71c8785f213dbbe483823cd2fde))
- **session:** Open anchored stores through symlinked ancestors on macOS in [#3755](https://github.com/agent-of-empires/agent-of-empires/pull/3755) by [@njbrake](https://github.com/njbrake) ([`0ab3f81`](https://github.com/agent-of-empires/agent-of-empires/commit/0ab3f8133108713e12548afd3ab0632a655abf24))
- Complete client context review follow-ups in [#3748](https://github.com/agent-of-empires/agent-of-empires/pull/3748) by [@jerome-benoit](https://github.com/jerome-benoit) ([`44aa3a8`](https://github.com/agent-of-empires/agent-of-empires/commit/44aa3a81ea107ec8fc9542c1c8d96fa72d9d11bd))
- **status:** Stop reading the background-shell count as agent activity in [#3753](https://github.com/agent-of-empires/agent-of-empires/pull/3753) by [@njbrake](https://github.com/njbrake) ([`12af81f`](https://github.com/agent-of-empires/agent-of-empires/commit/12af81f520ea4a88f7704866b4e42921dccfb653))
- **sandbox:** Reclaim named ignore volumes stranded by a worktree move in [#3754](https://github.com/agent-of-empires/agent-of-empires/pull/3754) by [@njbrake](https://github.com/njbrake) ([`f85619a`](https://github.com/agent-of-empires/agent-of-empires/commit/f85619aa704627e2b5fa9c156c29c67edadb86f2))
- **migrations:** Sandbox-store migration review follow-ups (#3763-#3769) in [#3774](https://github.com/agent-of-empires/agent-of-empires/pull/3774) by [@njbrake](https://github.com/njbrake) ([`8876585`](https://github.com/agent-of-empires/agent-of-empires/commit/8876585ee2458a45f58350bea36322cdc86d8e12))
- **tests:** Stop HOME-reading tests racing the suite's HOME writers in [#3760](https://github.com/agent-of-empires/agent-of-empires/pull/3760) by [@njbrake](https://github.com/njbrake) ([`89f931d`](https://github.com/agent-of-empires/agent-of-empires/commit/89f931d0d486e8b496b780d5f344572523d24782))
- **acp:** Answer option-list permission requests with the picked option in [#3779](https://github.com/agent-of-empires/agent-of-empires/pull/3779) by [@njbrake](https://github.com/njbrake) ([`e7bf8ba`](https://github.com/agent-of-empires/agent-of-empires/commit/e7bf8baa42a973d70163c22e9cede02c80b1d99c))
- **web:** Stop Android IMEs from re-sending a word they retroactively compose in [#3751](https://github.com/agent-of-empires/agent-of-empires/pull/3751) by [@njbrake](https://github.com/njbrake) ([`59aec66`](https://github.com/agent-of-empires/agent-of-empires/commit/59aec660f1195977c38019901bf684c93be2c4db))
- **tui:** Open links in the preview in [#3749](https://github.com/agent-of-empires/agent-of-empires/pull/3749) by [@njbrake](https://github.com/njbrake) ([`07c5af9`](https://github.com/agent-of-empires/agent-of-empires/commit/07c5af9d2534e1c2b15bc43d6123131f4160aa5b))
- **vt:** Three review follow-ups on the VT grid live view (#3770-#3772) in [#3778](https://github.com/agent-of-empires/agent-of-empires/pull/3778) by [@njbrake](https://github.com/njbrake) ([`1fbd652`](https://github.com/agent-of-empires/agent-of-empires/commit/1fbd65232c2266ccc8c43fba1cea4576bf626c29))
- **tmux:** Advertise the key that returns to aoe after an attach in [#3736](https://github.com/agent-of-empires/agent-of-empires/pull/3736) by [@BTForIT](https://github.com/BTForIT) ([`311e3b8`](https://github.com/agent-of-empires/agent-of-empires/commit/311e3b828b3c6903123dccef6f346d3ad9b001ae))
- Add scroll to model dropdown when option list overflows in [#3747](https://github.com/agent-of-empires/agent-of-empires/pull/3747) by [@Istar-Eldritch](https://github.com/Istar-Eldritch) ([`5bf4c31`](https://github.com/agent-of-empires/agent-of-empires/commit/5bf4c31b7f92651da934a14a91f2127fe7d09459))
- **sandbox:** Prepare hook directory before container launch in [#3785](https://github.com/agent-of-empires/agent-of-empires/pull/3785) by [@clefru](https://github.com/clefru) ([`82a9822`](https://github.com/agent-of-empires/agent-of-empires/commit/82a982213dd4fde90cf10d9f0d6abd227033e1de))
- **session:** Never surface archived rows as Waiting in [#3786](https://github.com/agent-of-empires/agent-of-empires/pull/3786) by [@BTForIT](https://github.com/BTForIT) ([`9f3999f`](https://github.com/agent-of-empires/agent-of-empires/commit/9f3999f497d0d8c0e3dcbcf3b564d3a4db50c361))
- **session:** Configurable session-id poller budget with repair backoff in [#3787](https://github.com/agent-of-empires/agent-of-empires/pull/3787) by [@BTForIT](https://github.com/BTForIT) ([`c8ea633`](https://github.com/agent-of-empires/agent-of-empires/commit/c8ea63394a7a9ab42d03cf4b7e1374dc177e2d0b))
- **status:** Detect running turns across all omp composer shapes in [#3808](https://github.com/agent-of-empires/agent-of-empires/pull/3808) by [@larkinwc](https://github.com/larkinwc) ([`af6dd49`](https://github.com/agent-of-empires/agent-of-empires/commit/af6dd4918a00bc906a85e4c92f6e7241fa46f91c))
- Stop auto-minting stray profiles from -p; sink default last in [#3681](https://github.com/agent-of-empires/agent-of-empires/pull/3681) by [@BTForIT](https://github.com/BTForIT) ([`99e93bf`](https://github.com/agent-of-empires/agent-of-empires/commit/99e93bf6ee25e526470a08ca08a225a4be35a1a5))
- Restore the lib-test build and make load-Err fixtures root-safe in [#3815](https://github.com/agent-of-empires/agent-of-empires/pull/3815) by [@njbrake](https://github.com/njbrake) ([`5673763`](https://github.com/agent-of-empires/agent-of-empires/commit/5673763b8210c053ce30cfda2e4d20051bcf548f))
- **migrations:** Scope sandbox-copy progress counters to each move in [#3813](https://github.com/agent-of-empires/agent-of-empires/pull/3813) by [@njbrake](https://github.com/njbrake) ([`196bfad`](https://github.com/agent-of-empires/agent-of-empires/commit/196bfad2c86981a79744b26aed2d69d979fe3f8a))
- **sandbox:** Diagnose legacy mounts under declared agent config in [#3789](https://github.com/agent-of-empires/agent-of-empires/pull/3789) by [@jerome-benoit](https://github.com/jerome-benoit) ([`f4375d9`](https://github.com/agent-of-empires/agent-of-empires/commit/f4375d9b1ac5cdc53ae3694599d78e127312b2cd))
- **tests:** Repair the ACP test fixtures behind #3790 and #3811 in [#3814](https://github.com/agent-of-empires/agent-of-empires/pull/3814) by [@njbrake](https://github.com/njbrake) ([`9707df7`](https://github.com/agent-of-empires/agent-of-empires/commit/9707df714f7ed0866b8ac631462c2aaa1e1f84d3))
- Honor Codex hooks feature opt-out in [#3781](https://github.com/agent-of-empires/agent-of-empires/pull/3781) by [@jerome-benoit](https://github.com/jerome-benoit) ([`4f083ed`](https://github.com/agent-of-empires/agent-of-empires/commit/4f083edd35f9db557c91edf7a2f914f74a65e564))
- Get main green on the sun_path and capture-lease regressions in [#3823](https://github.com/agent-of-empires/agent-of-empires/pull/3823) by [@njbrake](https://github.com/njbrake) ([`b4098e0`](https://github.com/agent-of-empires/agent-of-empires/commit/b4098e0939a4f4f78e00974736c43670fa48c76a))
- **migrations:** Stop the v027 store move expanding and re-flushing everything in [#3821](https://github.com/agent-of-empires/agent-of-empires/pull/3821) by [@njbrake](https://github.com/njbrake) ([`791ee3b`](https://github.com/agent-of-empires/agent-of-empires/commit/791ee3b44a9263c7189c1eed24903d8e7aed61f3))
- **tmux:** Prevent unread vt pipe replay after reseed in [#3759](https://github.com/agent-of-empires/agent-of-empires/pull/3759) by [@atirna](https://github.com/atirna) ([`bf875fe`](https://github.com/agent-of-empires/agent-of-empires/commit/bf875fecbd07858053f61934a13d80f850393250))
- **acp:** Give each runner generation one lifecycle owner in [#3758](https://github.com/agent-of-empires/agent-of-empires/pull/3758) by [@njbrake](https://github.com/njbrake) ([`e012f15`](https://github.com/agent-of-empires/agent-of-empires/commit/e012f15e04ace439a49b8284b02253959da5688b))
- **tui:** Refresh storage during live send in [#3782](https://github.com/agent-of-empires/agent-of-empires/pull/3782) by [@jerome-benoit](https://github.com/jerome-benoit) ([`2c9b81f`](https://github.com/agent-of-empires/agent-of-empires/commit/2c9b81f8a6081776fbf1bca793e85b916e42f692))
- **sandbox:** Reclaim per-session agent stores that no session owns in [#3820](https://github.com/agent-of-empires/agent-of-empires/pull/3820) by [@njbrake](https://github.com/njbrake) ([`8f0cece`](https://github.com/agent-of-empires/agent-of-empires/commit/8f0cece8143438559a10eb331a4dab7f2f3ae60f))
- **sandbox:** Keep the store through any purge that gets rolled back in [#3825](https://github.com/agent-of-empires/agent-of-empires/pull/3825) by [@njbrake](https://github.com/njbrake) ([`3f9e33a`](https://github.com/agent-of-empires/agent-of-empires/commit/3f9e33a48f150d132f11fe5a5c8804da5680ec63))
- **tests:** Measure the live cursor against the prompt the agent just drew in [#3826](https://github.com/agent-of-empires/agent-of-empires/pull/3826) by [@njbrake](https://github.com/njbrake) ([`366a53d`](https://github.com/agent-of-empires/agent-of-empires/commit/366a53d617fa0d502978b43fbdae05f8749c698f))
- **vt:** Map the seeded cursor onto the grid the capture actually filled in [#3831](https://github.com/agent-of-empires/agent-of-empires/pull/3831) by [@njbrake](https://github.com/njbrake) ([`df7e816`](https://github.com/agent-of-empires/agent-of-empires/commit/df7e8166e51b1a8ac0a3873d1905fbad6dc120c1))
- **sandbox:** Share one Claude credential file across sandboxes in [#3834](https://github.com/agent-of-empires/agent-of-empires/pull/3834) by [@njbrake](https://github.com/njbrake) ([`c5bcfd0`](https://github.com/agent-of-empires/agent-of-empires/commit/c5bcfd0085fab41822ae41fa0026091b4db47fb7))
- **web:** Keep terminal selection through streamed frames and bracket toolbar pastes in [#3830](https://github.com/agent-of-empires/agent-of-empires/pull/3830) by [@njbrake](https://github.com/njbrake) ([`111c148`](https://github.com/agent-of-empires/agent-of-empires/commit/111c148195b0ed7b039f6f85e3eb86ec00af3070))
- **tests:** Release the ready-marker pane causally, not on a sleep in [#3829](https://github.com/agent-of-empires/agent-of-empires/pull/3829) by [@njbrake](https://github.com/njbrake) ([`2e31f0a`](https://github.com/agent-of-empires/agent-of-empires/commit/2e31f0a36f6c5fc9fe27f2564a4cfe3ac2822c02))
- **vt:** Serialize concurrent resize declarations and pin the reseed link ordering in [#3827](https://github.com/agent-of-empires/agent-of-empires/pull/3827) by [@njbrake](https://github.com/njbrake) ([`7d965cf`](https://github.com/agent-of-empires/agent-of-empires/commit/7d965cf2973644a3633310fe66def9179ee27bf7))
- **acp:** Stop a cancel overtaking the prompt it is meant to stop by [@njbrake](https://github.com/njbrake) ([`7c61c14`](https://github.com/agent-of-empires/agent-of-empires/commit/7c61c149ecd71f25f4302951977fd5ed7014095c))
- **acp:** Order the plugin turn path behind its submission guard too in [#3844](https://github.com/agent-of-empires/agent-of-empires/pull/3844) by [@njbrake](https://github.com/njbrake) ([`0b351c0`](https://github.com/agent-of-empires/agent-of-empires/commit/0b351c0d73eaec490834b6cf8594ec9169e5c938))
- **pi:** Keep a Pi conversation when its transcript is gone in [#3833](https://github.com/agent-of-empires/agent-of-empires/pull/3833) by [@njbrake](https://github.com/njbrake) ([`0bd6dd5`](https://github.com/agent-of-empires/agent-of-empires/commit/0bd6dd53f2ed740f3f5f57bd6c07d9a75d71cc7e))
- **sandbox:** Place the mountpoint the shared credential file mounts over in [#3846](https://github.com/agent-of-empires/agent-of-empires/pull/3846) by [@njbrake](https://github.com/njbrake) ([`a9220ac`](https://github.com/agent-of-empires/agent-of-empires/commit/a9220ac1206e7ea8b98ab9c1d5c86d674ca82cd8))
- **server:** Hold the passphrase wall against unforwarded proxied requests in [#3849](https://github.com/agent-of-empires/agent-of-empires/pull/3849) by [@njbrake](https://github.com/njbrake) ([`b8e5c11`](https://github.com/agent-of-empires/agent-of-empires/commit/b8e5c115366a8deb00340656326bc6c11866873d))
- **web:** Hold the painted frame while a terminal selection is live in [#3847](https://github.com/agent-of-empires/agent-of-empires/pull/3847) by [@njbrake](https://github.com/njbrake) ([`02398dd`](https://github.com/agent-of-empires/agent-of-empires/commit/02398ddb9499062f2d52afed6c5f3eba0eff5366))
- **tmux:** Keep pipe-pane input off tmux that crashes on a dead pane in [#3792](https://github.com/agent-of-empires/agent-of-empires/pull/3792) by [@hairbui76](https://github.com/hairbui76) ([`d1c254e`](https://github.com/agent-of-empires/agent-of-empires/commit/d1c254ec2a7f9621a3fb0bdf95fcd1362536bc19))
- **sandbox:** Keep the host and sandbox Claude credential chains apart in [#3858](https://github.com/agent-of-empires/agent-of-empires/pull/3858) by [@njbrake](https://github.com/njbrake) ([`dd355b8`](https://github.com/agent-of-empires/agent-of-empires/commit/dd355b8bc119f109947358f521f5580e1c12608e))
- **sandbox:** Stop a blanked credential from wedging every sandbox in [#3866](https://github.com/agent-of-empires/agent-of-empires/pull/3866) by [@njbrake](https://github.com/njbrake) ([`5687bbd`](https://github.com/agent-of-empires/agent-of-empires/commit/5687bbdc8b7227e6d74e37ee819e05cf812101b5))


### Features

- **tui:** Configure new session open mode in [#3542](https://github.com/agent-of-empires/agent-of-empires/pull/3542) by [@athal7](https://github.com/athal7) ([`a5bdb7b`](https://github.com/agent-of-empires/agent-of-empires/commit/a5bdb7bca65f4ba1434d76154a224f1e58701a83))
- **server,tui:** Expose context resume availability in [#3647](https://github.com/agent-of-empires/agent-of-empires/pull/3647) by [@jerome-benoit](https://github.com/jerome-benoit) ([`471afe1`](https://github.com/agent-of-empires/agent-of-empires/commit/471afe195b05b5e120b78a5ba7f299b928e1e3bc))
- **sandbox:** Add container run-policy settings (#3581) in [#3623](https://github.com/agent-of-empires/agent-of-empires/pull/3623) by [@unbrice](https://github.com/unbrice) ([`7da0c5a`](https://github.com/agent-of-empires/agent-of-empires/commit/7da0c5adf71c0ff63dfca01593831e39977f0274))
- **migrations:** Show progress and a way to defer the sandbox store move in [#3757](https://github.com/agent-of-empires/agent-of-empires/pull/3757) by [@njbrake](https://github.com/njbrake) ([`12ee61f`](https://github.com/agent-of-empires/agent-of-empires/commit/12ee61f92d79b1f4b3067656c21b080ef123b4ab))
- **web:** Render the agent live view from the VT grid with whole frames and row patches in [#3762](https://github.com/agent-of-empires/agent-of-empires/pull/3762) by [@njbrake](https://github.com/njbrake) ([`eb0f382`](https://github.com/agent-of-empires/agent-of-empires/commit/eb0f3829db5e247e93fcbd2d8ec7a88d29d44ad2))
- **acp:** Runner terminates the ACP protocol and the relay socket is retired (#1054 Phase C) in [#3538](https://github.com/agent-of-empires/agent-of-empires/pull/3538) by [@Seluj78](https://github.com/Seluj78) ([`d97cd4d`](https://github.com/agent-of-empires/agent-of-empires/commit/d97cd4d99c4b198b1dde2ccf613cb158014a8096))
- **web:** Reuse the searchable project picker for extra repos in [#3791](https://github.com/agent-of-empires/agent-of-empires/pull/3791) by [@cwrau](https://github.com/cwrau) ([`6f3ebe8`](https://github.com/agent-of-empires/agent-of-empires/commit/6f3ebe8205183071bcf0d4810e5cd630fbd52e18))


### Performance

- **build:** Cut dev-profile debug info to shrink target dirs in [#3729](https://github.com/agent-of-empires/agent-of-empires/pull/3729) by [@njbrake](https://github.com/njbrake) ([`06b2732`](https://github.com/agent-of-empires/agent-of-empires/commit/06b273217cd50a193b1f2bf6da413a9a4314102e))
- **migrations:** Move a sandbox store when its session starts, not on every boot in [#3761](https://github.com/agent-of-empires/agent-of-empires/pull/3761) by [@njbrake](https://github.com/njbrake) ([`376db9f`](https://github.com/agent-of-empires/agent-of-empires/commit/376db9f2dd3de2204d6d24afa00c81da2a9eb6b3))



### New Contributors

- [@larkinwc](https://github.com/larkinwc) made their first contribution in [#3808](https://github.com/agent-of-empires/agent-of-empires/pull/3808)
- [@clefru](https://github.com/clefru) made their first contribution in [#3785](https://github.com/agent-of-empires/agent-of-empires/pull/3785)
- [@Istar-Eldritch](https://github.com/Istar-Eldritch) made their first contribution in [#3747](https://github.com/agent-of-empires/agent-of-empires/pull/3747)
- [@unbrice](https://github.com/unbrice) made their first contribution in [#3623](https://github.com/agent-of-empires/agent-of-empires/pull/3623)
- [@stable-release](https://github.com/stable-release) made their first contribution in [#3727](https://github.com/agent-of-empires/agent-of-empires/pull/3727)
- [@staccDOTsol](https://github.com/staccDOTsol) made their first contribution in [#3699](https://github.com/agent-of-empires/agent-of-empires/pull/3699)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.15.3...v1.16.0
## [1.15.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.15.3) - 2026-09-02



### Bug Fixes

- **ci:** Key the PR-template escape hatches on the head branch in [#3700](https://github.com/agent-of-empires/agent-of-empires/pull/3700) by [@njbrake](https://github.com/njbrake) ([`fc792b2`](https://github.com/agent-of-empires/agent-of-empires/commit/fc792b2c857910d525688f4885ec966a9908c3cf))
- **ci:** Constrain the Nix hash PR lookup to the base repository in [#3706](https://github.com/agent-of-empires/agent-of-empires/pull/3706) by [@njbrake](https://github.com/njbrake) ([`03c4fba`](https://github.com/agent-of-empires/agent-of-empires/commit/03c4fba9cd804ddb027f7e1af578b13798d48436))
- **status:** Decide an unwitnessed idle from a single observation in [#3717](https://github.com/agent-of-empires/agent-of-empires/pull/3717) by [@njbrake](https://github.com/njbrake) ([`6038459`](https://github.com/agent-of-empires/agent-of-empires/commit/6038459d8ddd60e3efc4927dee6579b84603d5e1))


### Features

- **tui:** Pre-size every open session's pane to its preview rect in [#3709](https://github.com/agent-of-empires/agent-of-empires/pull/3709) by [@njbrake](https://github.com/njbrake) ([`b00049e`](https://github.com/agent-of-empires/agent-of-empires/commit/b00049e22daaf2e921bf94a92be6d77e3ce34360))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.15.2...v1.15.3
## [1.15.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.15.2) - 2026-09-02



### Bug Fixes

- Persist TUI group deletion in [#3565](https://github.com/agent-of-empires/agent-of-empires/pull/3565) by [@jerome-benoit](https://github.com/jerome-benoit) ([`4008b29`](https://github.com/agent-of-empires/agent-of-empires/commit/4008b29da3979760e9559b8a6b7733a2ceafd169))
- **session:** Stop sessions opening on an agent folder-trust prompt in [#3589](https://github.com/agent-of-empires/agent-of-empires/pull/3589) by [@njbrake](https://github.com/njbrake) ([`0bcdffb`](https://github.com/agent-of-empires/agent-of-empires/commit/0bcdffb2547fefd94b70b0f0cec066777f79f94e))
- **tmux:** Require a selected option before reading an approval prompt in [#3563](https://github.com/agent-of-empires/agent-of-empires/pull/3563) by [@blueagledev](https://github.com/blueagledev) ([`ed16ca6`](https://github.com/agent-of-empires/agent-of-empires/commit/ed16ca684c77ea01189eb9fe734c6fa0fedc9e3c))
- **acp:** Gate the debug-only handshake-failure import in [#3597](https://github.com/agent-of-empires/agent-of-empires/pull/3597) by [@njbrake](https://github.com/njbrake) ([`2827780`](https://github.com/agent-of-empires/agent-of-empires/commit/28277809adc3d0c575946d84b2d2d0a51c3aa4e2))
- Recover from half-closed runner relay in [#3578](https://github.com/agent-of-empires/agent-of-empires/pull/3578) by [@aaiyer](https://github.com/aaiyer) ([`9dc2420`](https://github.com/agent-of-empires/agent-of-empires/commit/9dc2420ece3d3cd7b204bc48adb16450d1cade97))
- **session:** Make Pi's conversation authoritative instead of guessed in [#3579](https://github.com/agent-of-empires/agent-of-empires/pull/3579) by [@njbrake](https://github.com/njbrake) ([`c050d6f`](https://github.com/agent-of-empires/agent-of-empires/commit/c050d6f308617a9fe36840724457acda9ef38dbd))
- Capture compressed Codex rollouts in [#3580](https://github.com/agent-of-empires/agent-of-empires/pull/3580) by [@mikemikimike](https://github.com/mikemikimike) ([`6dd64b1`](https://github.com/agent-of-empires/agent-of-empires/commit/6dd64b1bb96272975b5071dda748888b7c852431))
- **acp:** Default the structured-view agent to claude-code in [#3583](https://github.com/agent-of-empires/agent-of-empires/pull/3583) by [@njbrake](https://github.com/njbrake) ([`a4001cb`](https://github.com/agent-of-empires/agent-of-empires/commit/a4001cb1e47cb92d1e445a84be7766863994d666))
- **acp:** Stop the queue drain delivering into a running turn in [#3618](https://github.com/agent-of-empires/agent-of-empires/pull/3618) by [@njbrake](https://github.com/njbrake) ([`1e7c236`](https://github.com/agent-of-empires/agent-of-empires/commit/1e7c236892318a4e293996f5d6a4893abd94af74))
- **tmux:** Stop a parallel refresh clobbering a forced session cache in [#3598](https://github.com/agent-of-empires/agent-of-empires/pull/3598) by [@njbrake](https://github.com/njbrake) ([`6a4e873`](https://github.com/agent-of-empires/agent-of-empires/commit/6a4e8733c487485514bf2f614e234e580f1d308f))
- Preserve utf-8 names when stopping sessions in [#3584](https://github.com/agent-of-empires/agent-of-empires/pull/3584) by [@xianjianlf2](https://github.com/xianjianlf2) ([`4f6356f`](https://github.com/agent-of-empires/agent-of-empires/commit/4f6356f729d614761dc4b164408975f6fabfbb76))
- **tests:** Isolate opencode data paths in the live harness in [#3634](https://github.com/agent-of-empires/agent-of-empires/pull/3634) by [@njbrake](https://github.com/njbrake) ([`37d3f4c`](https://github.com/agent-of-empires/agent-of-empires/commit/37d3f4c18b582d61ec9acf393b7f1e4b099405a2))
- **tmux:** Close the vt resync snapshot/reader race in [#3636](https://github.com/agent-of-empires/agent-of-empires/pull/3636) by [@njbrake](https://github.com/njbrake) ([`b4ac181`](https://github.com/agent-of-empires/agent-of-empires/commit/b4ac18131cea68bf6ce8f3edeb7c122fbcbb0897))
- **status:** Restore Vibe's vertical activity text and braille-only spinner in [#3635](https://github.com/agent-of-empires/agent-of-empires/pull/3635) by [@njbrake](https://github.com/njbrake) ([`cbbd951`](https://github.com/agent-of-empires/agent-of-empires/commit/cbbd95198f69fef1495885935307e38bea6072fd))
- **status:** Apply configured rule precedence and date the activity stamp in [#3633](https://github.com/agent-of-empires/agent-of-empires/pull/3633) by [@njbrake](https://github.com/njbrake) ([`3aaba92`](https://github.com/agent-of-empires/agent-of-empires/commit/3aaba923b2c1495ac370b6128311a4a117c8f1bf))
- **session:** Seed folder trust in the config dir a custom agent reads in [#3599](https://github.com/agent-of-empires/agent-of-empires/pull/3599) by [@njbrake](https://github.com/njbrake) ([`778ca04`](https://github.com/agent-of-empires/agent-of-empires/commit/778ca045a68d72bb7299f37662ce8d2feefbe799))
- **tmux:** Frame batched hidden env reads so continuations cannot spoof a key in [#3628](https://github.com/agent-of-empires/agent-of-empires/pull/3628) by [@njbrake](https://github.com/njbrake) ([`22ac1e1`](https://github.com/agent-of-empires/agent-of-empires/commit/22ac1e17aad59c5d816c61c3c6042dfbb99d4923))
- **acp:** Give prompt submission one per-session authority in [#3639](https://github.com/agent-of-empires/agent-of-empires/pull/3639) by [@njbrake](https://github.com/njbrake) ([`51ee1e8`](https://github.com/agent-of-empires/agent-of-empires/commit/51ee1e81e3411f27077e2303bab8824d429374d0))
- **tui:** Remove every synchronous tmux command from the paint path in [#3537](https://github.com/agent-of-empires/agent-of-empires/pull/3537) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e8ac1c4`](https://github.com/agent-of-empires/agent-of-empires/commit/e8ac1c4d2859d1bd0617096325c7a3966f898e4a))
- **status:** Carry detection state across every poll boundary in [#3672](https://github.com/agent-of-empires/agent-of-empires/pull/3672) by [@njbrake](https://github.com/njbrake) ([`e51297c`](https://github.com/agent-of-empires/agent-of-empires/commit/e51297c4e7d9d5dedf0e362525c9bb2dc1263afe))
- **tmux:** Detect OMP 18.0.10 active turns in [#3586](https://github.com/agent-of-empires/agent-of-empires/pull/3586) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9740549`](https://github.com/agent-of-empires/agent-of-empires/commit/9740549405ab61d0c71546b4ba27910830e0e3c1))
- **acp:** Complete the per-session prompt-submission barrier in [#3673](https://github.com/agent-of-empires/agent-of-empires/pull/3673) by [@njbrake](https://github.com/njbrake) ([`6ed1e0c`](https://github.com/agent-of-empires/agent-of-empires/commit/6ed1e0c77c19a5b65390c6a7719684a5cecc1b1a))
- **acp:** Align aoe-agent node, sdk and model contracts in [#3656](https://github.com/agent-of-empires/agent-of-empires/pull/3656) by [@zerone0x](https://github.com/zerone0x) ([`919b711`](https://github.com/agent-of-empires/agent-of-empires/commit/919b711470128c7e38581d98a45457b110cd331a))
- **agents:** Disable Qwen and Kiro resume without capture in [#3570](https://github.com/agent-of-empires/agent-of-empires/pull/3570) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e82a046`](https://github.com/agent-of-empires/agent-of-empires/commit/e82a0467a73d38ce3242b0bf8c33844ec7372c13))
- **tui:** Publish a capture-pane frame before arming the VT channel on retarget in [#3690](https://github.com/agent-of-empires/agent-of-empires/pull/3690) by [@njbrake](https://github.com/njbrake) ([`ef3c340`](https://github.com/agent-of-empires/agent-of-empires/commit/ef3c340f14e7409ca55444f9371f80253451e0a0))
- **worktree:** Relocate worktrees that have submodules instead of failing on git's refusal in [#3696](https://github.com/agent-of-empires/agent-of-empires/pull/3696) by [@Seluj78](https://github.com/Seluj78) ([`a63675c`](https://github.com/agent-of-empires/agent-of-empires/commit/a63675c69988c3531ff67e48ae386c3c46dc1513))
- **sv:** Rebuild the runtime on a fold change in [#3676](https://github.com/agent-of-empires/agent-of-empires/pull/3676) by [@xande](https://github.com/xande) ([`a6e1d0f`](https://github.com/agent-of-empires/agent-of-empires/commit/a6e1d0f307f3222f8a02591f0f6fe1b99e037835))


### Features

- Add prime-agent support in [#3486](https://github.com/agent-of-empires/agent-of-empires/pull/3486) by [@jerome-benoit](https://github.com/jerome-benoit) ([`ecbdf5d`](https://github.com/agent-of-empires/agent-of-empires/commit/ecbdf5d34171e107296522d10294496c442f2ec7))


### Performance

- **tui:** Cut idle subprocess churn and render-thread capture forks in [#3612](https://github.com/agent-of-empires/agent-of-empires/pull/3612) by [@njbrake](https://github.com/njbrake) ([`90bc4aa`](https://github.com/agent-of-empires/agent-of-empires/commit/90bc4aa6ef4efa359692c402f4d6c8aeebf4ef99))
- **tui:** Move trashed-row reconciliation off the first-frame path in [#3615](https://github.com/agent-of-empires/agent-of-empires/pull/3615) by [@njbrake](https://github.com/njbrake) ([`95a9edd`](https://github.com/agent-of-empires/agent-of-empires/commit/95a9eddc4df1e892097a27049aa01f44386f78b3))



### New Contributors

- [@xande](https://github.com/xande) made their first contribution in [#3676](https://github.com/agent-of-empires/agent-of-empires/pull/3676)
- [@xianjianlf2](https://github.com/xianjianlf2) made their first contribution in [#3584](https://github.com/agent-of-empires/agent-of-empires/pull/3584)
- [@mikemikimike](https://github.com/mikemikimike) made their first contribution in [#3580](https://github.com/agent-of-empires/agent-of-empires/pull/3580)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.15.1...v1.15.2
## [1.15.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.15.1) - 2026-08-28



### Bug Fixes

- **tmux:** Rekey sessions after title persistence in [#3425](https://github.com/agent-of-empires/agent-of-empires/pull/3425) by [@jerome-benoit](https://github.com/jerome-benoit) ([`bf2de19`](https://github.com/agent-of-empires/agent-of-empires/commit/bf2de19810c230c222b7ee941aeadbe99ffc4021))
- Warn when an agent_detect_as wrapper runs its base adapter in structured view in [#3483](https://github.com/agent-of-empires/agent-of-empires/pull/3483) by [@jerome-benoit](https://github.com/jerome-benoit) ([`c5da982`](https://github.com/agent-of-empires/agent-of-empires/commit/c5da982430d75576ac55e11e5965ab707f8d6a0c))
- Acp doctor flags adapters below the version floor aoe enforces in [#3484](https://github.com/agent-of-empires/agent-of-empires/pull/3484) by [@jerome-benoit](https://github.com/jerome-benoit) ([`ec6b6d0`](https://github.com/agent-of-empires/agent-of-empires/commit/ec6b6d04dea7e0e023490012916481a4dd910f41))
- **session:** Resolve the detect_as alias at launch, and re-resolve it on tool swap in [#3509](https://github.com/agent-of-empires/agent-of-empires/pull/3509) by [@njbrake](https://github.com/njbrake) ([`057d2d8`](https://github.com/agent-of-empires/agent-of-empires/commit/057d2d8dd7ec73b1fcf707bbc386026daa913254))
- **session:** Stop passive status stamps from wiping concurrent archives in [#3481](https://github.com/agent-of-empires/agent-of-empires/pull/3481) by [@jerome-benoit](https://github.com/jerome-benoit) ([`bbc4532`](https://github.com/agent-of-empires/agent-of-empires/commit/bbc45320fcdeaf7edf3835fb431baf19aee50694))
- **web:** Keep the sidebar long-press menu open on Android in [#3506](https://github.com/agent-of-empires/agent-of-empires/pull/3506) by [@Seluj78](https://github.com/Seluj78) ([`9f233a2`](https://github.com/agent-of-empires/agent-of-empires/commit/9f233a2a37eaf6ff30d907ceafd3e57b81673fa3))
- **session:** Require a transcript on disk before emitting --resume in [#3413](https://github.com/agent-of-empires/agent-of-empires/pull/3413) by [@blueagledev](https://github.com/blueagledev) ([`e75abee`](https://github.com/agent-of-empires/agent-of-empires/commit/e75abeea1544fa5fb73b3f8a62e8189e58533423))
- **tmux:** Read abbreviated Claude token counters as Running in [#3488](https://github.com/agent-of-empires/agent-of-empires/pull/3488) by [@jerome-benoit](https://github.com/jerome-benoit) ([`167e1cc`](https://github.com/agent-of-empires/agent-of-empires/commit/167e1cc241dd5ba05c5ae6fbbefec2ea1cca3038))
- **web:** Enforce per-cell width in live terminal rows so fallback glyphs cannot shift columns in [#3490](https://github.com/agent-of-empires/agent-of-empires/pull/3490) by [@jerome-benoit](https://github.com/jerome-benoit) ([`c738b9b`](https://github.com/agent-of-empires/agent-of-empires/commit/c738b9bc5c235d022b07a34d26a5e22aeaa466e6))
- **session:** Drop the apply_status_intent stamp that wipes concurrent archives in [#3511](https://github.com/agent-of-empires/agent-of-empires/pull/3511) by [@jerome-benoit](https://github.com/jerome-benoit) ([`5b16d21`](https://github.com/agent-of-empires/agent-of-empires/commit/5b16d21ad0970aee640141b10e5dcd08942bb05b))
- **hooks:** Pass the real path as hook bind-mount source so podman machine can see it in [#3485](https://github.com/agent-of-empires/agent-of-empires/pull/3485) by [@jerome-benoit](https://github.com/jerome-benoit) ([`0182f4b`](https://github.com/agent-of-empires/agent-of-empires/commit/0182f4b3d6b6198c1b599f7aa8f92e326d0da644))
- **cli:** Expose snoozed_until and pinned_at in list and session JSON in [#3489](https://github.com/agent-of-empires/agent-of-empires/pull/3489) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9e97091`](https://github.com/agent-of-empires/agent-of-empires/commit/9e970918a064a74b307d1d6303e95ff3d434a7a2))
- **tui:** Stop forking tmux per row in Terminal and Tool views in [#3518](https://github.com/agent-of-empires/agent-of-empires/pull/3518) by [@njbrake](https://github.com/njbrake) ([`dd1ef42`](https://github.com/agent-of-empires/agent-of-empires/commit/dd1ef42c9d7833c0660e9aabe6a3abfd3743a0d3))
- **tmux:** Anchor the pi hint scan to the input box so derivative footers read Running in [#3482](https://github.com/agent-of-empires/agent-of-empires/pull/3482) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e7ab5a7`](https://github.com/agent-of-empires/agent-of-empires/commit/e7ab5a75e347c8aee8ce0cbeaf6feb4231b19530))
- **tui:** Make profile moves loss-safe in [#3427](https://github.com/agent-of-empires/agent-of-empires/pull/3427) by [@jerome-benoit](https://github.com/jerome-benoit) ([`1819e7b`](https://github.com/agent-of-empires/agent-of-empires/commit/1819e7b4fa98e09f3cb45b2abd0a9290649ec8fd))
- **tmux:** Omp approval, plan review and preset loaders read true state in [#3494](https://github.com/agent-of-empires/agent-of-empires/pull/3494) by [@jerome-benoit](https://github.com/jerome-benoit) ([`95a1822`](https://github.com/agent-of-empires/agent-of-empires/commit/95a18227170abaf53f7e195378a4dcbed48a5f6a))
- **test:** Restore the agent_detect_as registry after mutating tests in [#3510](https://github.com/agent-of-empires/agent-of-empires/pull/3510) by [@jerome-benoit](https://github.com/jerome-benoit) ([`a013726`](https://github.com/agent-of-empires/agent-of-empires/commit/a013726998f8df77b7581c711aec1efca251c198))
- **test:** Unbreak the macOS lib suite and de-race the live session-list reads in [#3535](https://github.com/agent-of-empires/agent-of-empires/pull/3535) by [@Seluj78](https://github.com/Seluj78) ([`f226e21`](https://github.com/agent-of-empires/agent-of-empires/commit/f226e216e1b12a272030aa3a960904d16907f97a))
- **tmux:** Detect custom OMP spinner frames in [#3523](https://github.com/agent-of-empires/agent-of-empires/pull/3523) by [@jerome-benoit](https://github.com/jerome-benoit) ([`4e3eba7`](https://github.com/agent-of-empires/agent-of-empires/commit/4e3eba7d6ced2e8365221f3a66a2c878abd1f987))
- Preserve lifecycle badge in new session in [#3522](https://github.com/agent-of-empires/agent-of-empires/pull/3522) by [@jerome-benoit](https://github.com/jerome-benoit) ([`a7007de`](https://github.com/agent-of-empires/agent-of-empires/commit/a7007debf5f3bcf7cffeeeea957d3451d1f41674))
- **serve:** Mark structured sessions unread when an ACP turn ends in [#3530](https://github.com/agent-of-empires/agent-of-empires/pull/3530) by [@Seluj78](https://github.com/Seluj78) ([`0798f3a`](https://github.com/agent-of-empires/agent-of-empires/commit/0798f3a62afdce5b9ddeafec0336ab340e470226))
- **web:** One-row cursor/mouse offset in split live terminal windows in [#3526](https://github.com/agent-of-empires/agent-of-empires/pull/3526) by [@jerome-benoit](https://github.com/jerome-benoit) ([`5988e95`](https://github.com/agent-of-empires/agent-of-empires/commit/5988e9589a74ce6cff562507882eea1e8e41fa22))
- **tui:** Translate split preview cursor by pane origin in [#3547](https://github.com/agent-of-empires/agent-of-empires/pull/3547) by [@jerome-benoit](https://github.com/jerome-benoit) ([`125ab20`](https://github.com/agent-of-empires/agent-of-empires/commit/125ab204af689fbaff8e1cacf210fc9d58d15f4f))
- **session:** Reconcile interrupted profile moves from a durable journal in [#3527](https://github.com/agent-of-empires/agent-of-empires/pull/3527) by [@jerome-benoit](https://github.com/jerome-benoit) ([`89faf44`](https://github.com/agent-of-empires/agent-of-empires/commit/89faf4442395e20871f77f88cb71d01c6c77072e))
- **session:** Keep Kimi's anchored id when the index is shared in [#3524](https://github.com/agent-of-empires/agent-of-empires/pull/3524) by [@jerome-benoit](https://github.com/jerome-benoit) ([`ecffb86`](https://github.com/agent-of-empires/agent-of-empires/commit/ecffb860bdbd6fb45f3f7f79fbd172d8da0c58ba))
- **tmux:** Preserve UTF-8 session names in [#3540](https://github.com/agent-of-empires/agent-of-empires/pull/3540) by [@atirna](https://github.com/atirna) ([`522a7d2`](https://github.com/agent-of-empires/agent-of-empires/commit/522a7d2ed2f117da5b84b985a4188b0f1faeb48e))
- Cancel timed-out ACP runner handshakes in [#3476](https://github.com/agent-of-empires/agent-of-empires/pull/3476) by [@aaiyer](https://github.com/aaiyer) ([`1c18744`](https://github.com/agent-of-empires/agent-of-empires/commit/1c18744e8d3379d6f3cdec51ebd7fc72e922f1ed))


### Features

- **web:** Search box for the new-session wizard's project picker in [#3503](https://github.com/agent-of-empires/agent-of-empires/pull/3503) by [@Seluj78](https://github.com/Seluj78) ([`fb0e7af`](https://github.com/agent-of-empires/agent-of-empires/commit/fb0e7afb9d4c77c2e9e1467bccb2a81b76b912cb))
- Add agent lifecycle states, mark gemini deprecated in [#3495](https://github.com/agent-of-empires/agent-of-empires/pull/3495) by [@jerome-benoit](https://github.com/jerome-benoit) ([`bcf4a57`](https://github.com/agent-of-empires/agent-of-empires/commit/bcf4a57828cf34630247247c4cebbe0e9a7dfdec))
- **session:** Reconcile a stale worktree project_path when the directory moves outside aoe in [#3531](https://github.com/agent-of-empires/agent-of-empires/pull/3531) by [@Seluj78](https://github.com/Seluj78) ([`fdb46c3`](https://github.com/agent-of-empires/agent-of-empires/commit/fdb46c3fcd69640b3fa61657f825689fe592297a))


### Performance

- **tmux:** Take one liveness snapshot per pass, not per instance in [#3508](https://github.com/agent-of-empires/agent-of-empires/pull/3508) by [@jona-wilmsmann](https://github.com/jona-wilmsmann) ([`adc053c`](https://github.com/agent-of-empires/agent-of-empires/commit/adc053c24b73b975acb54f66813f555c68de48a3))
- **tui:** Stop re-forking capture-pane for an idle preview pane in [#3559](https://github.com/agent-of-empires/agent-of-empires/pull/3559) by [@Eric162](https://github.com/Eric162) ([`22cf7fb`](https://github.com/agent-of-empires/agent-of-empires/commit/22cf7fba75345420b216300c6f5158c4bfa12e0e))



### New Contributors

- [@aaiyer](https://github.com/aaiyer) made their first contribution in [#3476](https://github.com/agent-of-empires/agent-of-empires/pull/3476)
- [@atirna](https://github.com/atirna) made their first contribution in [#3540](https://github.com/agent-of-empires/agent-of-empires/pull/3540)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.15.0...v1.15.1
## [1.15.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.15.0) - 2026-08-21



### Bug Fixes

- **session:** Attribute OMP captures to the launching pane in [#3230](https://github.com/agent-of-empires/agent-of-empires/pull/3230) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e7a35d7`](https://github.com/agent-of-empires/agent-of-empires/commit/e7a35d75420e6eee43f409cff0491ca32353064e))
- **tui:** Keep poller repair off the render loop in [#3348](https://github.com/agent-of-empires/agent-of-empires/pull/3348) by [@njbrake](https://github.com/njbrake) ([`5c79164`](https://github.com/agent-of-empires/agent-of-empires/commit/5c7916444bcca9d9cc1123deb2c7b39f607cbb68))
- **tui:** Preserve trailing bg fills in preview captures in [#3339](https://github.com/agent-of-empires/agent-of-empires/pull/3339) by [@mikaoelitiana](https://github.com/mikaoelitiana) ([`ca81ec3`](https://github.com/agent-of-empires/agent-of-empires/commit/ca81ec3a0039c6a4ca16ef4a99160c098d2ee4d8))
- **tui:** Keep held keys out of paste bursts in [#3352](https://github.com/agent-of-empires/agent-of-empires/pull/3352) by [@njbrake](https://github.com/njbrake) ([`76e86b6`](https://github.com/agent-of-empires/agent-of-empires/commit/76e86b635674495a33b9a78e78a71b356a66bc73))
- **tui:** Truncate settings custom-instruction preview on a char boundary in [#3354](https://github.com/agent-of-empires/agent-of-empires/pull/3354) by [@BTForIT](https://github.com/BTForIT) ([`56ebc37`](https://github.com/agent-of-empires/agent-of-empires/commit/56ebc375fc0c2ca750c1d39718e7615aeeba3e3d))
- **send:** Claude Enter swallowed by paste-burst window leaves unsubmitted [Pasted text] in [#3355](https://github.com/agent-of-empires/agent-of-empires/pull/3355) by [@BTForIT](https://github.com/BTForIT) ([`9a6db1a`](https://github.com/agent-of-empires/agent-of-empires/commit/9a6db1ab8068779e01c886839c172f2e5a2a7a16))
- **acp:** Allow switching structured sessions to configured custom agents in [#3338](https://github.com/agent-of-empires/agent-of-empires/pull/3338) by [@karljuhlthefool](https://github.com/karljuhlthefool) ([`44cda8d`](https://github.com/agent-of-empires/agent-of-empires/commit/44cda8d088c48d8c1bd8448b6331cf070610b31e))
- **config:** Stop advertising inert repo [tmux] and [sound] overrides in [#3359](https://github.com/agent-of-empires/agent-of-empires/pull/3359) by [@MatthewWolff](https://github.com/MatthewWolff) ([`98953c9`](https://github.com/agent-of-empires/agent-of-empires/commit/98953c95506ae7a0635676cb535fc6b1e4df4400))
- **tui:** Give the synthetic scratch bucket its own group identity in [#3357](https://github.com/agent-of-empires/agent-of-empires/pull/3357) by [@MatthewWolff](https://github.com/MatthewWolff) ([`e7c5780`](https://github.com/agent-of-empires/agent-of-empires/commit/e7c5780c7e79258c1c475a63b03136a318324768))
- **config:** Surface config load errors and unrecognized keys in [#3358](https://github.com/agent-of-empires/agent-of-empires/pull/3358) by [@MatthewWolff](https://github.com/MatthewWolff) ([`9382840`](https://github.com/agent-of-empires/agent-of-empires/commit/938284044d7786ff808647e017039f67f7180aed))
- **tui:** Report sandbox container usage in System Health in [#3365](https://github.com/agent-of-empires/agent-of-empires/pull/3365) by [@njbrake](https://github.com/njbrake) ([`dda9a27`](https://github.com/agent-of-empires/agent-of-empires/commit/dda9a27f701d32d50e24c28ca9a21af7df8ac1a8))
- **test:** Wait for the pane command to exec instead of sleeping 200ms in [#3367](https://github.com/agent-of-empires/agent-of-empires/pull/3367) by [@njbrake](https://github.com/njbrake) ([`05f9206`](https://github.com/agent-of-empires/agent-of-empires/commit/05f9206e6eb68a2b14e52a2c18eb249853f11984))
- **acp:** Forward non-Claude provider keys to their ACP adapters in [#3360](https://github.com/agent-of-empires/agent-of-empires/pull/3360) by [@MatthewWolff](https://github.com/MatthewWolff) ([`de6dc53`](https://github.com/agent-of-empires/agent-of-empires/commit/de6dc539366d32b51b2cf6b5b05087895f3b735c))
- **web:** Fall back to main-thread highlighting when the diff worker fails to load in [#3363](https://github.com/agent-of-empires/agent-of-empires/pull/3363) by [@Seluj78](https://github.com/Seluj78) ([`2f106f1`](https://github.com/agent-of-empires/agent-of-empires/commit/2f106f19cb33b786298569ab15d3c7d43e8e1e33))
- **session:** Resolve a stale agent_detect_as alias instead of freezing at Idle in [#3398](https://github.com/agent-of-empires/agent-of-empires/pull/3398) by [@njbrake](https://github.com/njbrake) ([`9881155`](https://github.com/agent-of-empires/agent-of-empires/commit/9881155bec50631976503b5b3140ab6688df7d6a))
- **logging:** Keep expected git failures and disabled plugins out of WARN in [#3404](https://github.com/agent-of-empires/agent-of-empires/pull/3404) by [@njbrake](https://github.com/njbrake) ([`82cefed`](https://github.com/agent-of-empires/agent-of-empires/commit/82cefedd11d072f6dd8b02b78fd53b09d02f4134))
- **serve:** Stop reporting a force-stop teardown race as a server fault in [#3406](https://github.com/agent-of-empires/agent-of-empires/pull/3406) by [@njbrake](https://github.com/njbrake) ([`dd05c9b`](https://github.com/agent-of-empires/agent-of-empires/commit/dd05c9b8dc42d40a98cbc4153161c01dba67fb64))
- **logging:** Put method and route template on http.request completion in [#3405](https://github.com/agent-of-empires/agent-of-empires/pull/3405) by [@njbrake](https://github.com/njbrake) ([`9b0572f`](https://github.com/agent-of-empires/agent-of-empires/commit/9b0572f7bf4fba2c27f79801ed336f3e90a2ae7b))
- **config:** Never treat the global config.toml as a repo config in [#3407](https://github.com/agent-of-empires/agent-of-empires/pull/3407) by [@njbrake](https://github.com/njbrake) ([`71bf927`](https://github.com/agent-of-empires/agent-of-empires/commit/71bf927308291a2029b84aa77edc06212128ff2a))
- **tui:** Confirm the quick-delete shortcut instead of trashing on one keystroke in [#3408](https://github.com/agent-of-empires/agent-of-empires/pull/3408) by [@klubrake](https://github.com/klubrake) ([`efb73ae`](https://github.com/agent-of-empires/agent-of-empires/commit/efb73aef36e82eef36adf187f6eaaea6fc1e388f))
- **session:** Resolve Claude's config dir per profile when reading its state in [#3410](https://github.com/agent-of-empires/agent-of-empires/pull/3410) by [@njbrake](https://github.com/njbrake) ([`d2b76ff`](https://github.com/agent-of-empires/agent-of-empires/commit/d2b76ff13797dc32ef49bc43697ab662dbd03890))
- **web:** Let diff comments send to a dormant session, and say why when Send is blocked in [#3416](https://github.com/agent-of-empires/agent-of-empires/pull/3416) by [@Seluj78](https://github.com/Seluj78) ([`26e5fe9`](https://github.com/agent-of-empires/agent-of-empires/commit/26e5fe9399463c1fa7d979f4eee511b092a7431f))
- **web:** Splice slash commands at the caret through the DOM in [#3420](https://github.com/agent-of-empires/agent-of-empires/pull/3420) by [@Seluj78](https://github.com/Seluj78) ([`c6a41c4`](https://github.com/agent-of-empires/agent-of-empires/commit/c6a41c4069a814243126e30dce5ee5fa2bd5d2f7))
- **sv:** Adopt the daemon's turn_active so steered prompts stop wedging the composer in [#3419](https://github.com/agent-of-empires/agent-of-empires/pull/3419) by [@Seluj78](https://github.com/Seluj78) ([`5d9dccb`](https://github.com/agent-of-empires/agent-of-empires/commit/5d9dccbdb103cf3b295a9a87c200e96deeb0a351))
- **session:** Scope hermes conversation capture to the project in [#3381](https://github.com/agent-of-empires/agent-of-empires/pull/3381) by [@jerome-benoit](https://github.com/jerome-benoit) ([`8a5a4ed`](https://github.com/agent-of-empires/agent-of-empires/commit/8a5a4ed867ab0a0d5200f5785f4094e380f8982d))
- **tmux:** Omp provider errors and retries no longer read Idle in [#3383](https://github.com/agent-of-empires/agent-of-empires/pull/3383) by [@jerome-benoit](https://github.com/jerome-benoit) ([`5e38f7f`](https://github.com/agent-of-empires/agent-of-empires/commit/5e38f7f9db6396c36aaa916aefd0d6a50c5bff94))
- **tmux:** Read Claude's folder-trust prompt as waiting, not idle in [#3412](https://github.com/agent-of-empires/agent-of-empires/pull/3412) by [@blueagledev](https://github.com/blueagledev) ([`a4361e8`](https://github.com/agent-of-empires/agent-of-empires/commit/a4361e88dae9b037c3ae4d043b4ffea704837567))
- **tui:** Let tmux decide bracketed paste on live-send multi-line pastes in [#3431](https://github.com/agent-of-empires/agent-of-empires/pull/3431) by [@klubrake](https://github.com/klubrake) ([`0910523`](https://github.com/agent-of-empires/agent-of-empires/commit/0910523bf483fc49187f421ac24575e429654b81))
- **acp:** Scope ambient Claude credentials in [#3382](https://github.com/agent-of-empires/agent-of-empires/pull/3382) by [@shixi-li](https://github.com/shixi-li) ([`710ac06`](https://github.com/agent-of-empires/agent-of-empires/commit/710ac06eeef8188a75a6c633b588aba6de47e1be))
- **tmux:** Require an idle pane for the folder-trust arm in [#3447](https://github.com/agent-of-empires/agent-of-empires/pull/3447) by [@njbrake](https://github.com/njbrake) ([`e04d727`](https://github.com/agent-of-empires/agent-of-empires/commit/e04d7270abde31fa9b06b054b160fcc7a4e09cb2))
- **acp:** Accept standard session/load response in [#3385](https://github.com/agent-of-empires/agent-of-empires/pull/3385) by [@amatouhake](https://github.com/amatouhake) ([`07751aa`](https://github.com/agent-of-empires/agent-of-empires/commit/07751aa1236ccb0c6958832e69df0b849b41018d))
- **build:** Stop watching .git/index for the build-version rerun trigger in [#3432](https://github.com/agent-of-empires/agent-of-empires/pull/3432) by [@cwrau](https://github.com/cwrau) ([`b094cf9`](https://github.com/agent-of-empires/agent-of-empires/commit/b094cf961f4b2b161c1a1cce2f3ba99839ed57b9))
- **session:** Require a regular file in the Claude transcript scan in [#3454](https://github.com/agent-of-empires/agent-of-empires/pull/3454) by [@blueagledev](https://github.com/blueagledev) ([`a7ebc08`](https://github.com/agent-of-empires/agent-of-empires/commit/a7ebc08e2095b05667651bff18cd3329e8e0a885))
- **sv:** Keep workers alive for cwd-stable renames in [#3428](https://github.com/agent-of-empires/agent-of-empires/pull/3428) by [@jerome-benoit](https://github.com/jerome-benoit) ([`5762f00`](https://github.com/agent-of-empires/agent-of-empires/commit/5762f006588742765b877df75135bae3380809e6))
- **session:** Reject duplicate smart rename titles in [#3426](https://github.com/agent-of-empires/agent-of-empires/pull/3426) by [@jerome-benoit](https://github.com/jerome-benoit) ([`42c9b9d`](https://github.com/agent-of-empires/agent-of-empires/commit/42c9b9dd8e216ffc399f0725eb7bb5a203174e8f))
- **storage:** Preserve atomic write error contract in [#3423](https://github.com/agent-of-empires/agent-of-empires/pull/3423) by [@jerome-benoit](https://github.com/jerome-benoit) ([`6500195`](https://github.com/agent-of-empires/agent-of-empires/commit/6500195718192b91aa7bb3d8e50b3c008432e308))
- **tui:** Finalize session creation atomically in [#3424](https://github.com/agent-of-empires/agent-of-empires/pull/3424) by [@jerome-benoit](https://github.com/jerome-benoit) ([`7148ad5`](https://github.com/agent-of-empires/agent-of-empires/commit/7148ad5efac4f44d7ee1598fd9ddd1a71a67d1a1))
- **session:** Require a regular file in the container transcript scan in [#3467](https://github.com/agent-of-empires/agent-of-empires/pull/3467) by [@blueagledev](https://github.com/blueagledev) ([`4861602`](https://github.com/agent-of-empires/agent-of-empires/commit/48616026b06ebc60a0deca9b1e6e340f2221e9cd))
- **containers:** Bound runtime control commands in [#3458](https://github.com/agent-of-empires/agent-of-empires/pull/3458) by [@jerome-benoit](https://github.com/jerome-benoit) ([`560d6a8`](https://github.com/agent-of-empires/agent-of-empires/commit/560d6a8d0b63f4e1a285790ffa1ebf898afb7798))
- **web:** Keep plugin panes closed by default in [#3464](https://github.com/agent-of-empires/agent-of-empires/pull/3464) by [@karljuhlthefool](https://github.com/karljuhlthefool) ([`91e3370`](https://github.com/agent-of-empires/agent-of-empires/commit/91e3370268cd8c919f7da3bb4f48f75886d5da1e))
- **git:** Bound worktree mutation commands in [#3457](https://github.com/agent-of-empires/agent-of-empires/pull/3457) by [@jerome-benoit](https://github.com/jerome-benoit) ([`d91186f`](https://github.com/agent-of-empires/agent-of-empires/commit/d91186f82c5253c133dd2c24b5064afa778ab62f))
- **core:** Enforce session rename uniqueness in [#3411](https://github.com/agent-of-empires/agent-of-empires/pull/3411) by [@jerome-benoit](https://github.com/jerome-benoit) ([`c93e0ec`](https://github.com/agent-of-empires/agent-of-empires/commit/c93e0ec4c99c6e69e93d7421fefe20ca2e8f5f2a))


### Features

- **tui:** Add codex quick permission responses in [#3347](https://github.com/agent-of-empires/agent-of-empires/pull/3347) by [@athal7](https://github.com/athal7) ([`4768122`](https://github.com/agent-of-empires/agent-of-empires/commit/4768122945874beac2f29ecf95be65ad98bfdd36))
- **tui:** Add optional memory diagnostics strip in [#3326](https://github.com/agent-of-empires/agent-of-empires/pull/3326) by [@MatthewWolff](https://github.com/MatthewWolff) ([`9ed5799`](https://github.com/agent-of-empires/agent-of-empires/commit/9ed579937cde8bf29c1d2873dd3e7c4612d6ece7))
- **plugin:** Add home-pane UI extensions in [#3346](https://github.com/agent-of-empires/agent-of-empires/pull/3346) by [@MatthewWolff](https://github.com/MatthewWolff) ([`8d69fb3`](https://github.com/agent-of-empires/agent-of-empires/commit/8d69fb379d3fa0be4f85abfd4cc27b9290cc917e))
- **web:** Add conversation font size controls to the structured view in [#3299](https://github.com/agent-of-empires/agent-of-empires/pull/3299) by [@summelon](https://github.com/summelon) ([`1dec841`](https://github.com/agent-of-empires/agent-of-empires/commit/1dec8419e69a0a97a5379c9d3c2460ab2b3fab19))
- **worktree:** Per-repo base branches in multi-repo workspaces, and a per-repo diff base in [#3333](https://github.com/agent-of-empires/agent-of-empires/pull/3333) by [@Seluj78](https://github.com/Seluj78) ([`59628ac`](https://github.com/agent-of-empires/agent-of-empires/commit/59628acac833286e53f0e55323600e37a8885e74))
- **cli:** Filter and expose session state in `aoe list` in [#3361](https://github.com/agent-of-empires/agent-of-empires/pull/3361) by [@MatthewWolff](https://github.com/MatthewWolff) ([`2110173`](https://github.com/agent-of-empires/agent-of-empires/commit/21101735671f9fef396de098a399920a0df6e6e5))
- **sv:** Mobile UX fixes, agent inheritance, sandbox sub-agent transcript in [#3386](https://github.com/agent-of-empires/agent-of-empires/pull/3386) by [@njbrake](https://github.com/njbrake) ([`67407b6`](https://github.com/agent-of-empires/agent-of-empires/commit/67407b6e6e5590efbd69979b38e1a650f2a06f8b))
- **web:** Show hidden folders toggle in the directory browser in [#3443](https://github.com/agent-of-empires/agent-of-empires/pull/3443) by [@Seluj78](https://github.com/Seluj78) ([`a412957`](https://github.com/agent-of-empires/agent-of-empires/commit/a41295782a3bf029f0f11639f9b8af78bf9f0147))
- **cli:** Add state and timestamps to `session show --json` in [#3414](https://github.com/agent-of-empires/agent-of-empires/pull/3414) by [@blueagledev](https://github.com/blueagledev) ([`a5d33d0`](https://github.com/agent-of-empires/agent-of-empires/commit/a5d33d06ce3b6ba65addcb8dbedfed14eafed5c0))


### Other

- Merge pull request #3345 from jerome-benoit/test/absolute-shell-path-independent in [#3345](https://github.com/agent-of-empires/agent-of-empires/pull/3345) by [@njbrake](https://github.com/njbrake) ([`b25f96d`](https://github.com/agent-of-empires/agent-of-empires/commit/b25f96d51c1353d24ec8c9516e672eb8b2a69362))
- Remove Star History section from README by [@njbrake](https://github.com/njbrake) ([`f1177fc`](https://github.com/agent-of-empires/agent-of-empires/commit/f1177fc289fad11e75d5d2be2b27daf1d36b7b31))



### New Contributors

- [@karljuhlthefool](https://github.com/karljuhlthefool) made their first contribution in [#3464](https://github.com/agent-of-empires/agent-of-empires/pull/3464)
- [@blueagledev](https://github.com/blueagledev) made their first contribution in [#3467](https://github.com/agent-of-empires/agent-of-empires/pull/3467)
- [@amatouhake](https://github.com/amatouhake) made their first contribution in [#3385](https://github.com/agent-of-empires/agent-of-empires/pull/3385)
- [@klubrake](https://github.com/klubrake) made their first contribution in [#3431](https://github.com/agent-of-empires/agent-of-empires/pull/3431)
- [@floze-the-genius](https://github.com/floze-the-genius) made their first contribution in [#3356](https://github.com/agent-of-empires/agent-of-empires/pull/3356)
- [@mikaoelitiana](https://github.com/mikaoelitiana) made their first contribution in [#3339](https://github.com/agent-of-empires/agent-of-empires/pull/3339)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.14.1...v1.15.0
## [1.14.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.14.1) - 2026-08-12



### Bug Fixes

- **session:** Forward host env to structured-view agents in [#3266](https://github.com/agent-of-empires/agent-of-empires/pull/3266) by [@njbrake](https://github.com/njbrake) ([`b40982d`](https://github.com/agent-of-empires/agent-of-empires/commit/b40982db9da57a23e20c8b6213beade7daaeac95))
- **containers:** Accept Apple container 1.0+ inspect status shape in [#3263](https://github.com/agent-of-empires/agent-of-empires/pull/3263) by [@shixi-li](https://github.com/shixi-li) ([`985de43`](https://github.com/agent-of-empires/agent-of-empires/commit/985de4392d22c9870444e34821de0dc6819eea4d))
- **web:** Scope skills spec status locators past the update banner in [#3273](https://github.com/agent-of-empires/agent-of-empires/pull/3273) by [@njbrake](https://github.com/njbrake) ([`b5855f6`](https://github.com/agent-of-empires/agent-of-empires/commit/b5855f66cc3ffc61c8c87773f2212f73aabb4667))
- **session:** Reject shell-injection env keys at every ingestion point in [#3270](https://github.com/agent-of-empires/agent-of-empires/pull/3270) by [@jerome-benoit](https://github.com/jerome-benoit) ([`7159fb4`](https://github.com/agent-of-empires/agent-of-empires/commit/7159fb49355c14367eee80d0215f07ec18f1b160))
- **session:** Remove workspace dir non-recursively to protect user data in [#3271](https://github.com/agent-of-empires/agent-of-empires/pull/3271) by [@jerome-benoit](https://github.com/jerome-benoit) ([`55619b8`](https://github.com/agent-of-empires/agent-of-empires/commit/55619b8d44055a5cce6eb18f26fcc295eeba3608))
- **session:** Ignore Codex subagent rollouts during capture in [#3261](https://github.com/agent-of-empires/agent-of-empires/pull/3261) by [@jona-wilmsmann](https://github.com/jona-wilmsmann) ([`75d69ea`](https://github.com/agent-of-empires/agent-of-empires/commit/75d69ea451a3264190428bdf2c49b5f63f7d8b52))
- **tui:** Stop TUI from persisting structured-session status, and two related daemon-apply guards (#3201) in [#3209](https://github.com/agent-of-empires/agent-of-empires/pull/3209) by [@jerome-benoit](https://github.com/jerome-benoit) ([`c7e24ef`](https://github.com/agent-of-empires/agent-of-empires/commit/c7e24efe8e8131a2b64f0468a1cec9e45283824f))
- **web:** Improve iOS terminal input and scrolling in [#3286](https://github.com/agent-of-empires/agent-of-empires/pull/3286) by [@njbrake](https://github.com/njbrake) ([`6301a3b`](https://github.com/agent-of-empires/agent-of-empires/commit/6301a3bdf4603cfe921467a859492a5e4392edce))
- Repair push notification suppression by [@njbrake](https://github.com/njbrake) ([`f5e2550`](https://github.com/agent-of-empires/agent-of-empires/commit/f5e25503e34b05c3b13b93e706d8c0c9672530c8))
- Correct mobile recent sessions by [@njbrake](https://github.com/njbrake) ([`fb35819`](https://github.com/agent-of-empires/agent-of-empires/commit/fb35819943c0b07ad48e55d23e2a38344ca3c466))
- **web:** Preserve mobile live input through ownership handshake in [#3288](https://github.com/agent-of-empires/agent-of-empires/pull/3288) by [@njbrake](https://github.com/njbrake) ([`9cd37b6`](https://github.com/agent-of-empires/agent-of-empires/commit/9cd37b63f8dc46ff6ff0d0718f4195cc3406838f))
- **web:** Prevent iOS page scroll in alternate-screen terminals in [#3291](https://github.com/agent-of-empires/agent-of-empires/pull/3291) by [@njbrake](https://github.com/njbrake) ([`6954cd3`](https://github.com/agent-of-empires/agent-of-empires/commit/6954cd3fd048df61f892f4212552fdf3c9286cdb))
- **config:** Document env key grammar and quiet the hook-stdout warning in [#3292](https://github.com/agent-of-empires/agent-of-empires/pull/3292) by [@njbrake](https://github.com/njbrake) ([`7a4913e`](https://github.com/agent-of-empires/agent-of-empires/commit/7a4913e82f273db1d529fa495bdb57f136626dc4))
- Render terminal previews from tmux snapshots in [#3315](https://github.com/agent-of-empires/agent-of-empires/pull/3315) by [@njbrake](https://github.com/njbrake) ([`2df8c76`](https://github.com/agent-of-empires/agent-of-empires/commit/2df8c7644b708331deb33515830dee4adec869e1))
- **cli:** Error on duplicate session add in [#3311](https://github.com/agent-of-empires/agent-of-empires/pull/3311) by [@shixi-li](https://github.com/shixi-li) ([`62b3aab`](https://github.com/agent-of-empires/agent-of-empires/commit/62b3aab38d26ed466a38742012c61bd527acef1a))
- **sandbox:** Isolate Codex homes per session in [#3317](https://github.com/agent-of-empires/agent-of-empires/pull/3317) by [@njbrake](https://github.com/njbrake) ([`af50d46`](https://github.com/agent-of-empires/agent-of-empires/commit/af50d468958f8d43878ee2477aca6383ee49bdaa))
- **session:** Clear the old engine's session state on a tool swap in [#3289](https://github.com/agent-of-empires/agent-of-empires/pull/3289) by [@Eric162](https://github.com/Eric162) ([`6cbc4cb`](https://github.com/agent-of-empires/agent-of-empires/commit/6cbc4cb29a1160353819c117263e2540ad14953c))
- **web:** Align forwarded mouse clicks with live grid in [#3318](https://github.com/agent-of-empires/agent-of-empires/pull/3318) by [@njbrake](https://github.com/njbrake) ([`623767f`](https://github.com/agent-of-empires/agent-of-empires/commit/623767f900f1374a7b9f9027da85600fd926f7f1))
- Composite split panes in web terminal in [#3321](https://github.com/agent-of-empires/agent-of-empires/pull/3321) by [@njbrake](https://github.com/njbrake) ([`2e593c4`](https://github.com/agent-of-empires/agent-of-empires/commit/2e593c4a74b4fe42110581546df40c1dd16529b9))
- **session:** Keep host Codex resumes on their own conversation in [#3300](https://github.com/agent-of-empires/agent-of-empires/pull/3300) by [@bjkim95](https://github.com/bjkim95) ([`7559245`](https://github.com/agent-of-empires/agent-of-empires/commit/75592456f8e62c9d3e73e954705dbaa7f27cd2e3))
- Preserve working directory after login shell startup in [#3314](https://github.com/agent-of-empires/agent-of-empires/pull/3314) by [@adRn-s](https://github.com/adRn-s) ([`1271390`](https://github.com/agent-of-empires/agent-of-empires/commit/1271390bb67fe0d1f5c7fe943a01d5d8ae72ebc5))
- **tui:** Retain low-contrast fallback for permission selector focused choice in [#3269](https://github.com/agent-of-empires/agent-of-empires/pull/3269) by [@athal7](https://github.com/athal7) ([`2115427`](https://github.com/agent-of-empires/agent-of-empires/commit/21154272450b29efc755144730428dcda6ff6764))
- **cli:** Harden tmux dispatch for headless add --launch and send in [#3293](https://github.com/agent-of-empires/agent-of-empires/pull/3293) by [@athal7](https://github.com/athal7) ([`62008cd`](https://github.com/agent-of-empires/agent-of-empires/commit/62008cdd2da7b90c6022404ad280d30cc95e611c))
- **session:** Scope pi session-id fallback to the target project in [#3325](https://github.com/agent-of-empires/agent-of-empires/pull/3325) by [@athal7](https://github.com/athal7) ([`087fac2`](https://github.com/agent-of-empires/agent-of-empires/commit/087fac2ccfa5978ee443d59863b01534c369bb68))
- Preserve statuses when tmux probe fails in [#3335](https://github.com/agent-of-empires/agent-of-empires/pull/3335) by [@njbrake](https://github.com/njbrake) ([`f2b81a6`](https://github.com/agent-of-empires/agent-of-empires/commit/f2b81a62b7991dce6b88a956b21a21128627d818))
- **plugin:** Drop aoe-plugin topic results that carry no manifest in [#3330](https://github.com/agent-of-empires/agent-of-empires/pull/3330) by [@Seluj78](https://github.com/Seluj78) ([`174a2fc`](https://github.com/agent-of-empires/agent-of-empires/commit/174a2fcee27a61a346875166e0084395ff57a5b3))
- **web:** Drain queued structured-view prompts while the chat is unmounted in [#3332](https://github.com/agent-of-empires/agent-of-empires/pull/3332) by [@Seluj78](https://github.com/Seluj78) ([`47119c7`](https://github.com/agent-of-empires/agent-of-empires/commit/47119c7dc463c1aa7b654db8d3324a80abec2666))
- Classify absent tmux socket as no-server, not error in [#3341](https://github.com/agent-of-empires/agent-of-empires/pull/3341) by [@jerome-benoit](https://github.com/jerome-benoit) ([`afdcaf2`](https://github.com/agent-of-empires/agent-of-empires/commit/afdcaf2bfcfbc0559039e4674ad7895eaa8e5274))


### Features

- **cli:** Remove `aoe acp ps` in favour of `aoe ps --acp` in [#3208](https://github.com/agent-of-empires/agent-of-empires/pull/3208) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e3f46ef`](https://github.com/agent-of-empires/agent-of-empires/commit/e3f46ef69ac74ed2e7ec7c04dedb25af33162619))
- **agents:** Add omp permission_response with optional allow_always in [#3264](https://github.com/agent-of-empires/agent-of-empires/pull/3264) by [@athal7](https://github.com/athal7) ([`f287e61`](https://github.com/agent-of-empires/agent-of-empires/commit/f287e61109aa47751d9734cd4bb3d0f4496b9504))
- Show recent sessions on mobile home by [@njbrake](https://github.com/njbrake) ([`47c522e`](https://github.com/agent-of-empires/agent-of-empires/commit/47c522e10b8e92e580ba4a2507b95e7030849fad))
- **web:** Add collapsible header and composer on mobile conversations in [#3275](https://github.com/agent-of-empires/agent-of-empires/pull/3275) by [@summelon](https://github.com/summelon) ([`86ccdd1`](https://github.com/agent-of-empires/agent-of-empires/commit/86ccdd16ee19c91a91bbbd5a01fe061e494903e4))
- **tui:** Render Markdown files in diff viewer in [#3294](https://github.com/agent-of-empires/agent-of-empires/pull/3294) by [@alloutflo](https://github.com/alloutflo) ([`712e692`](https://github.com/agent-of-empires/agent-of-empires/commit/712e692ec96e5ec1bb4ade8bcc3529f994ce1e76))
- **sessions:** Add remote-owner (org) grouping axis to TUI and web sidebar in [#3284](https://github.com/agent-of-empires/agent-of-empires/pull/3284) by [@athal7](https://github.com/athal7) ([`d397ca0`](https://github.com/agent-of-empires/agent-of-empires/commit/d397ca06da732f0261eeab340fd8ddf34c1386d2))
- **agents:** Declarative status rules for custom agents in [#3139](https://github.com/agent-of-empires/agent-of-empires/pull/3139) by [@bjkim95](https://github.com/bjkim95) ([`e637915`](https://github.com/agent-of-empires/agent-of-empires/commit/e637915a963651b45a005919437fb0a740db72eb))


### Other

- Merge pull request #3287 from agent-of-empires/fix/push-notification-presence in [#3287](https://github.com/agent-of-empires/agent-of-empires/pull/3287) by [@njbrake](https://github.com/njbrake) ([`129bc48`](https://github.com/agent-of-empires/agent-of-empires/commit/129bc487d32d0c549cd38100ac2adb5026e3067d))



### New Contributors

- [@adRn-s](https://github.com/adRn-s) made their first contribution in [#3314](https://github.com/agent-of-empires/agent-of-empires/pull/3314)
- [@alloutflo](https://github.com/alloutflo) made their first contribution in [#3294](https://github.com/agent-of-empires/agent-of-empires/pull/3294)
- [@summelon](https://github.com/summelon) made their first contribution in [#3275](https://github.com/agent-of-empires/agent-of-empires/pull/3275)
- [@jona-wilmsmann](https://github.com/jona-wilmsmann) made their first contribution in [#3261](https://github.com/agent-of-empires/agent-of-empires/pull/3261)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.14.0...v1.14.1
## [1.14.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.14.0) - 2026-08-05



### Bug Fixes

- **tui:** Skip passive preview resize when session has attached client in [#3155](https://github.com/agent-of-empires/agent-of-empires/pull/3155) by [@nigel-dev](https://github.com/nigel-dev) ([`699f637`](https://github.com/agent-of-empires/agent-of-empires/commit/699f63722d76dc00b0baff65baaddc7e7be9b151))
- **tmux:** Resolve a session's tmux name by session id, not current title in [#3158](https://github.com/agent-of-empires/agent-of-empires/pull/3158) by [@njbrake](https://github.com/njbrake) ([`e5c2e38`](https://github.com/agent-of-empires/agent-of-empires/commit/e5c2e380e7df26d0cf411891cbf98d1f3f6f236c))
- **web:** Restore OSC 52 select-to-copy in the dashboard in [#3136](https://github.com/agent-of-empires/agent-of-empires/pull/3136) by [@flyinghail](https://github.com/flyinghail) ([`728e73a`](https://github.com/agent-of-empires/agent-of-empires/commit/728e73a62c5d626c7265d786ed38e30efc5cdf8a))
- **acp:** Release instance_lock before awaiting the worker, and withhold the publish until it is ready in [#3175](https://github.com/agent-of-empires/agent-of-empires/pull/3175) by [@Seluj78](https://github.com/Seluj78) ([`ce79939`](https://github.com/agent-of-empires/agent-of-empires/commit/ce799398263725cb6ad5f053931601789554cdf0))
- **serve:** Stop the phantom status_change loop on structured sessions in [#3162](https://github.com/agent-of-empires/agent-of-empires/pull/3162) by [@Seluj78](https://github.com/Seluj78) ([`69492c1`](https://github.com/agent-of-empires/agent-of-empires/commit/69492c1a69ba2a47565c20252845a7ef6ebdeef0))
- **tui:** Source structured-session status from the daemon in [#3170](https://github.com/agent-of-empires/agent-of-empires/pull/3170) by [@njbrake](https://github.com/njbrake) ([`0c9ccbf`](https://github.com/agent-of-empires/agent-of-empires/commit/0c9ccbf2d6bb55d998d39dfe765e2b8e03efdf33))
- **tmux:** Unstick stale-running Claude sessions with typed prompt text in [#3183](https://github.com/agent-of-empires/agent-of-empires/pull/3183) by [@njbrake](https://github.com/njbrake) ([`8981529`](https://github.com/agent-of-empires/agent-of-empires/commit/89815294052ab33cceb89d5954a38502334ebb0e))
- **web:** Guard crypto.randomUUID for insecure-context prompt sends in [#3180](https://github.com/agent-of-empires/agent-of-empires/pull/3180) by [@Seluj78](https://github.com/Seluj78) ([`b530b5a`](https://github.com/agent-of-empires/agent-of-empires/commit/b530b5a71c02f986a19847fe103301c83f2df32f))
- **session:** Run smart rename inside the sandbox container, and stop faking success in the TUI in [#3176](https://github.com/agent-of-empires/agent-of-empires/pull/3176) by [@Seluj78](https://github.com/Seluj78) ([`a9b525b`](https://github.com/agent-of-empires/agent-of-empires/commit/a9b525bfd1f2e35396f64129efc0a0202eb4f48d))
- **acp:** Stop inventing a rate-limit reset time when the agent reports none in [#3174](https://github.com/agent-of-empires/agent-of-empires/pull/3174) by [@Seluj78](https://github.com/Seluj78) ([`dd9d6c5`](https://github.com/agent-of-empires/agent-of-empires/commit/dd9d6c58767387b837f14a01bd04de650d738642))
- **session:** Avoid nested-runtime panic in opencode preassign in [#3165](https://github.com/agent-of-empires/agent-of-empires/pull/3165) by [@jakshi](https://github.com/jakshi) ([`54149c6`](https://github.com/agent-of-empires/agent-of-empires/commit/54149c60b5aedcb38554baf00b335b219c9917e1))
- Four bugs found in a live debug.log (ws heartbeat, phantom status transitions, wedged trash purge, worktree move gate) in [#3171](https://github.com/agent-of-empires/agent-of-empires/pull/3171) by [@njbrake](https://github.com/njbrake) ([`ba0c9dd`](https://github.com/agent-of-empires/agent-of-empires/commit/ba0c9ddcc641b2fdbe823469d1de16aa6fd3d47c))
- **cli:** Capture agent_session_id after CLI launch (#3169) in [#3177](https://github.com/agent-of-empires/agent-of-empires/pull/3177) by [@jerome-benoit](https://github.com/jerome-benoit) ([`7a7f9f5`](https://github.com/agent-of-empires/agent-of-empires/commit/7a7f9f5cfabc6295ffe8782f5b26c08d929a38f9))
- **acp:** Track the MultiSelectItems::String rename in schema 1.4.0 in [#3202](https://github.com/agent-of-empires/agent-of-empires/pull/3202) by [@njbrake](https://github.com/njbrake) ([`9b9cd95`](https://github.com/agent-of-empires/agent-of-empires/commit/9b9cd951021f807ec457b139332b014ca9e96eff))
- Include acp-worker adapter manifests in Nix build source in [#3205](https://github.com/agent-of-empires/agent-of-empires/pull/3205) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9ce82e0`](https://github.com/agent-of-empires/agent-of-empires/commit/9ce82e063f0df30eeba22530d42af90a9fb1026c))
- **acp:** Repair the terminal event an agent-initiated turn never gets in [#3192](https://github.com/agent-of-empires/agent-of-empires/pull/3192) by [@Seluj78](https://github.com/Seluj78) ([`9d3afe0`](https://github.com/agent-of-empires/agent-of-empires/commit/9d3afe05b7d5795b4b064d1d1db702c83693d470))
- **session:** Refuse repo-defined session launch commands in [#3185](https://github.com/agent-of-empires/agent-of-empires/pull/3185) by [@Seluj78](https://github.com/Seluj78) ([`2c43097`](https://github.com/agent-of-empires/agent-of-empires/commit/2c430971c36ff590d54931dff22c006795861d86))
- **config:** Write through symlinks in every atomic_write, not just the settings save in [#3188](https://github.com/agent-of-empires/agent-of-empires/pull/3188) by [@Seluj78](https://github.com/Seluj78) ([`a0f1e6e`](https://github.com/agent-of-empires/agent-of-empires/commit/a0f1e6ed9f554da3632522ea00054111ff9033fc))
- **session:** Never remove a default-branch worktree or delete the branch in [#3216](https://github.com/agent-of-empires/agent-of-empires/pull/3216) by [@Seluj78](https://github.com/Seluj78) ([`e0bea30`](https://github.com/agent-of-empires/agent-of-empires/commit/e0bea3000c6a31537fe6d62950e1e77b2fcf7991))
- **tui:** Make Ctrl+P open the worktree branch picker in [#3194](https://github.com/agent-of-empires/agent-of-empires/pull/3194) by [@shixi-li](https://github.com/shixi-li) ([`53c851f`](https://github.com/agent-of-empires/agent-of-empires/commit/53c851f953e2207be3c6da15c53410df90ec458e))
- **acp:** Name the /compact phase and queue sends during it instead of steering in [#3221](https://github.com/agent-of-empires/agent-of-empires/pull/3221) by [@Seluj78](https://github.com/Seluj78) ([`425275e`](https://github.com/agent-of-empires/agent-of-empires/commit/425275e9379f434bfdf9d2e5c5fe53c048f6ee5f))
- **acp:** Carry per-option description through elicitation parsing in [#3235](https://github.com/agent-of-empires/agent-of-empires/pull/3235) by [@Seluj78](https://github.com/Seluj78) ([`500dcb7`](https://github.com/agent-of-empires/agent-of-empires/commit/500dcb71baa0e3f2d42f33db8b5d537481ce1825))
- **acp:** Infer background sub-agent completion when end_turn is absent in [#3233](https://github.com/agent-of-empires/agent-of-empires/pull/3233) by [@Seluj78](https://github.com/Seluj78) ([`5525d87`](https://github.com/agent-of-empires/agent-of-empires/commit/5525d871c26ea0753f38ce2fdcb11b2108881038))
- **acp:** Stop a cancelled compaction leaving the session Running in [#3236](https://github.com/agent-of-empires/agent-of-empires/pull/3236) by [@Seluj78](https://github.com/Seluj78) ([`be15cfc`](https://github.com/agent-of-empires/agent-of-empires/commit/be15cfc85fe096dab34ed2add518fb64360e59bd))
- **tui:** Let a real repo named "scratch" be pinned in project view in [#3222](https://github.com/agent-of-empires/agent-of-empires/pull/3222) by [@njbrake](https://github.com/njbrake) ([`5d6d157`](https://github.com/agent-of-empires/agent-of-empires/commit/5d6d157c7dcc7b7e9159b5d2a98892c50653edff))
- **tui:** Stop a finished background agent's wait line pinning Running in [#3246](https://github.com/agent-of-empires/agent-of-empires/pull/3246) by [@njbrake](https://github.com/njbrake) ([`6589404`](https://github.com/agent-of-empires/agent-of-empires/commit/65894048b1f8837ecfcb680bbf4b0df69221b704))
- **tmux:** Stop the VT grid double-applying output emitted while arming in [#3247](https://github.com/agent-of-empires/agent-of-empires/pull/3247) by [@njbrake](https://github.com/njbrake) ([`e8bd017`](https://github.com/agent-of-empires/agent-of-empires/commit/e8bd017d5960eb06680f2315ac4821d1870723d9))
- **ci:** Harden the Nix embedded-asset checker and its cache trigger in [#3220](https://github.com/agent-of-empires/agent-of-empires/pull/3220) by [@jerome-benoit](https://github.com/jerome-benoit) ([`01f25bb`](https://github.com/agent-of-empires/agent-of-empires/commit/01f25bb8ebe3c8dd8919c589e0e8a862d36a0e9c))
- **tmux:** Honor [tmux] mouse at global and profile scope in [#3227](https://github.com/agent-of-empires/agent-of-empires/pull/3227) by [@njbrake](https://github.com/njbrake) ([`8d19685`](https://github.com/agent-of-empires/agent-of-empires/commit/8d1968501c9e51055805f6e8891a9eb0d5e0f412))
- **update:** Warn when daemon verification is inconclusive in [#3231](https://github.com/agent-of-empires/agent-of-empires/pull/3231) by [@Seluj78](https://github.com/Seluj78) ([`ba605bb`](https://github.com/agent-of-empires/agent-of-empires/commit/ba605bb58ee6c186c42bdcc2d8260d1b5cd6b238))
- **telemetry:** Exclude trashed sessions from the session census in [#3259](https://github.com/agent-of-empires/agent-of-empires/pull/3259) by [@Seluj78](https://github.com/Seluj78) ([`d702762`](https://github.com/agent-of-empires/agent-of-empires/commit/d70276204e50399f5e854338203698b8eee714d3))
- **session:** Self-heal agent_session_id from read-only CLI commands in [#3226](https://github.com/agent-of-empires/agent-of-empires/pull/3226) by [@jerome-benoit](https://github.com/jerome-benoit) ([`f8a813c`](https://github.com/agent-of-empires/agent-of-empires/commit/f8a813cd9b3b6b85939acf719765ada11dab957f))
- **session:** Quote a shell-active --model value in extra_args at launch in [#3249](https://github.com/agent-of-empires/agent-of-empires/pull/3249) by [@BTForIT](https://github.com/BTForIT) ([`d1a94ec`](https://github.com/agent-of-empires/agent-of-empires/commit/d1a94ecb3c2472225f76e59eac64263cb6775e8c))


### Features

- **tui:** Show every tmux pane in the session preview in [#3141](https://github.com/agent-of-empires/agent-of-empires/pull/3141) by [@Eric162](https://github.com/Eric162) ([`4f4f3b9`](https://github.com/agent-of-empires/agent-of-empires/commit/4f4f3b91db527e0d49a3fc7d96b338762115a7bf))
- **web:** Compact (slim) sidebar mode for mobile in [#3099](https://github.com/agent-of-empires/agent-of-empires/pull/3099) by [@Seluj78](https://github.com/Seluj78) ([`6fefdf6`](https://github.com/agent-of-empires/agent-of-empires/commit/6fefdf634bfb20b03fc17426859dbd27e0ced2ab))
- **serve:** Add locked-down CityHall client mode (AOE_CITYHALL_MODE) in [#2853](https://github.com/agent-of-empires/agent-of-empires/pull/2853) by [@Seluj78](https://github.com/Seluj78) ([`f207dba`](https://github.com/agent-of-empires/agent-of-empires/commit/f207dba2c64063ac35f35fea6e5288b0b23530e3))
- **tui:** Render the plugin pane and row-column slots in the native TUI in [#3163](https://github.com/agent-of-empires/agent-of-empires/pull/3163) by [@Seluj78](https://github.com/Seluj78) ([`0c92e46`](https://github.com/agent-of-empires/agent-of-empires/commit/0c92e46b423608add2d2f437751e836ae6a37930))
- **acp:** Install pinned ACP adapters on demand, drop npm install -g in [#3101](https://github.com/agent-of-empires/agent-of-empires/pull/3101) by [@Seluj78](https://github.com/Seluj78) ([`e6dd11d`](https://github.com/agent-of-empires/agent-of-empires/commit/e6dd11de19a95fd6dcbfabcdbeb65f9e3ef4ea9e))
- **session:** Attach a project to a running session across CLI, TUI, and web in [#3164](https://github.com/agent-of-empires/agent-of-empires/pull/3164) by [@Seluj78](https://github.com/Seluj78) ([`cbe7e0b`](https://github.com/agent-of-empires/agent-of-empires/commit/cbe7e0b28fd91b964746320a3ce18eee3ccda624))
- **server:** Expose sleep-inhibit runtime state (enabled/held/backend-available) in [#3184](https://github.com/agent-of-empires/agent-of-empires/pull/3184) by [@jerome-benoit](https://github.com/jerome-benoit) ([`a7d2b0d`](https://github.com/agent-of-empires/agent-of-empires/commit/a7d2b0d60f447527bbb4d066cc0896dc59bb0c04))
- **server:** Make the REST API usable by external work-queue dispatchers in [#3187](https://github.com/agent-of-empires/agent-of-empires/pull/3187) by [@Seluj78](https://github.com/Seluj78) ([`2d02dff`](https://github.com/agent-of-empires/agent-of-empires/commit/2d02dffdd5966ba81c6ea08dca45120bec4e99a1))
- **acp:** Steer mid-turn prompts into the running turn instead of rejecting them in [#3210](https://github.com/agent-of-empires/agent-of-empires/pull/3210) by [@Seluj78](https://github.com/Seluj78) ([`368eb8b`](https://github.com/agent-of-empires/agent-of-empires/commit/368eb8b3a5f47381010f55106e123a2caa04018b))
- **cityhall:** Export and apply a CityHall config bundle in [#3191](https://github.com/agent-of-empires/agent-of-empires/pull/3191) by [@Seluj78](https://github.com/Seluj78) ([`8ccf3f2`](https://github.com/agent-of-empires/agent-of-empires/commit/8ccf3f275bf41182aa13d65a8602641f0da93647))
- **plugin-api:** Grow the pane block vocabulary (api_version 12) in [#3244](https://github.com/agent-of-empires/agent-of-empires/pull/3244) by [@Seluj78](https://github.com/Seluj78) ([`fcb17d4`](https://github.com/agent-of-empires/agent-of-empires/commit/fcb17d4ed8c230ba2936e6a1bbefda55064f283a))
- **cityhall:** Install the bundle's SSH key for git in [#3251](https://github.com/agent-of-empires/agent-of-empires/pull/3251) by [@Seluj78](https://github.com/Seluj78) ([`a600869`](https://github.com/agent-of-empires/agent-of-empires/commit/a600869e20361f2bbd9896a5b269669d43ad0588))
- **web:** Add Empty Trash bulk action to dashboard Trash section in [#3206](https://github.com/agent-of-empires/agent-of-empires/pull/3206) by [@jerome-benoit](https://github.com/jerome-benoit) ([`b2fdc3e`](https://github.com/agent-of-empires/agent-of-empires/commit/b2fdc3e8d673031cc56cb898abdc4f8c11ee3614))
- **acp:** Let an operator restrict which agents a session may use in [#3248](https://github.com/agent-of-empires/agent-of-empires/pull/3248) by [@Seluj78](https://github.com/Seluj78) ([`21fa47a`](https://github.com/agent-of-empires/agent-of-empires/commit/21fa47ad3e8972b18ed705d05c26c009dffa17f2))
- **acp:** Opt-in compaction reminder with a configurable context threshold in [#3256](https://github.com/agent-of-empires/agent-of-empires/pull/3256) by [@Seluj78](https://github.com/Seluj78) ([`b3fd4ef`](https://github.com/agent-of-empires/agent-of-empires/commit/b3fd4efac7c289f7720449e89d8f6831e87ba047))
- **skills:** Manage and share skills across agents from TUI, web, and CLI in [#3242](https://github.com/agent-of-empires/agent-of-empires/pull/3242) by [@Seluj78](https://github.com/Seluj78) ([`c9f0178`](https://github.com/agent-of-empires/agent-of-empires/commit/c9f0178e1a2a465dbbb05e9f082c4fd034a48b26))
- **session:** Add host_hooks.before_session to mint host agent env at spawn in [#3257](https://github.com/agent-of-empires/agent-of-empires/pull/3257) by [@hairbui76](https://github.com/hairbui76) ([`c4b032a`](https://github.com/agent-of-empires/agent-of-empires/commit/c4b032a77bd05ad990a9cd86e080036156e6df85))


### Other

- Revert "share the live playwright build across shards" in [#3168](https://github.com/agent-of-empires/agent-of-empires/pull/3168) by [@njbrake](https://github.com/njbrake) ([`c857547`](https://github.com/agent-of-empires/agent-of-empires/commit/c857547cf043d8e2fa3d1b22e2ac3323fe9fb806))


### Performance

- **test:** Run the e2e suite in parallel instead of fully serialized by [@njbrake](https://github.com/njbrake) ([`3e02779`](https://github.com/agent-of-empires/agent-of-empires/commit/3e027792c317e062caffabcd4ae46fb7dc87ab6a))
- **web:** Use external sourcemaps for the mocked coverage bundle by [@njbrake](https://github.com/njbrake) ([`c53a0b0`](https://github.com/agent-of-empires/agent-of-empires/commit/c53a0b01f31f196ca19a6393e8f3ca8f53cd5d59))
- **ci:** Cut PR wall clock on a concurrency-bound Tests workflow by [@njbrake](https://github.com/njbrake) ([`ce6f6b7`](https://github.com/agent-of-empires/agent-of-empires/commit/ce6f6b7888669ea1f872aaa836ba324aef4cbcf9))



### New Contributors

- [@hairbui76](https://github.com/hairbui76) made their first contribution in [#3257](https://github.com/agent-of-empires/agent-of-empires/pull/3257)
- [@jakshi](https://github.com/jakshi) made their first contribution in [#3165](https://github.com/agent-of-empires/agent-of-empires/pull/3165)
- [@nigel-dev](https://github.com/nigel-dev) made their first contribution in [#3155](https://github.com/agent-of-empires/agent-of-empires/pull/3155)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.13.2...v1.14.0
## [1.13.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.13.2) - 2026-07-29



### Bug Fixes

- **acp:** Show real rate-limit reset time and continue the turn on resume in [#3061](https://github.com/agent-of-empires/agent-of-empires/pull/3061) by [@Seluj78](https://github.com/Seluj78) ([`b8c2bea`](https://github.com/agent-of-empires/agent-of-empires/commit/b8c2bea8a9219f34fea72fefc8b7e22271c1ac65))
- Refresh local TUI token after rotation in [#3003](https://github.com/agent-of-empires/agent-of-empires/pull/3003) by [@amanzainal](https://github.com/amanzainal) ([`69edb72`](https://github.com/agent-of-empires/agent-of-empires/commit/69edb72548b1e241ac7158bf34fead906d8eacc1))
- **session:** Persist engine swap from the restart dialog in [#3077](https://github.com/agent-of-empires/agent-of-empires/pull/3077) by [@Eric162](https://github.com/Eric162) ([`9309c64`](https://github.com/agent-of-empires/agent-of-empires/commit/9309c6421fb7070899a8a886f901f75a8776d008))
- **web:** Render opencode subagent (task) as a subagent card, not a bare think card in [#3074](https://github.com/agent-of-empires/agent-of-empires/pull/3074) by [@Seluj78](https://github.com/Seluj78) ([`ae83a9a`](https://github.com/agent-of-empires/agent-of-empires/commit/ae83a9ab1c60cd2232a54e8df62a967f1cd13e07))
- **web:** Add missing subagentToolNames to OMP agent profile in [#3081](https://github.com/agent-of-empires/agent-of-empires/pull/3081) by [@njbrake](https://github.com/njbrake) ([`f89e6fe`](https://github.com/agent-of-empires/agent-of-empires/commit/f89e6fe46b2d05bd4f157a126a1bd7c510836844))
- **session:** Wire OMP session capture so --resume works in [#3078](https://github.com/agent-of-empires/agent-of-empires/pull/3078) by [@njbrake](https://github.com/njbrake) ([`2a96c43`](https://github.com/agent-of-empires/agent-of-empires/commit/2a96c436428aefa776e7a75e16316f3ceab34d1c))
- **web:** Scope last-session restore to standalone PWA launch in [#3072](https://github.com/agent-of-empires/agent-of-empires/pull/3072) by [@cwrau](https://github.com/cwrau) ([`5dc514c`](https://github.com/agent-of-empires/agent-of-empires/commit/5dc514c3eef3e0d8f07a68ecb10b8038459c5f00))
- **serve:** Drop stored ACP session id on /clear so restart starts fresh in [#3083](https://github.com/agent-of-empires/agent-of-empires/pull/3083) by [@Seluj78](https://github.com/Seluj78) ([`752f830`](https://github.com/agent-of-empires/agent-of-empires/commit/752f830f7cb1f5181ca33587bc3487d565bc3844))
- **test:** Retry recovery_lock reacquire to absorb CI scheduling gap in [#3082](https://github.com/agent-of-empires/agent-of-empires/pull/3082) by [@Seluj78](https://github.com/Seluj78) ([`06ba67e`](https://github.com/agent-of-empires/agent-of-empires/commit/06ba67e0f17bb111e5ad1bfb158612ec28b4de48))
- **acp:** Stop long-running Terminal keepalives from spawning phantom tool-call cards in [#3085](https://github.com/agent-of-empires/agent-of-empires/pull/3085) by [@Seluj78](https://github.com/Seluj78) ([`c47717f`](https://github.com/agent-of-empires/agent-of-empires/commit/c47717f791c12c0e9eb373ed3586ed093d12f2e4))
- **acp:** Synthesize Write-tool diffs and stop tool-start merges from dropping them in [#3093](https://github.com/agent-of-empires/agent-of-empires/pull/3093) by [@lucas-m-1](https://github.com/lucas-m-1) ([`4940bf0`](https://github.com/agent-of-empires/agent-of-empires/commit/4940bf045424d7397028eada279f46ab365c90e3))
- **live:** Web takeover wins the size-owner lock; keyboard-safe sizing and smooth scrolling on mobile in [#3096](https://github.com/agent-of-empires/agent-of-empires/pull/3096) by [@njbrake](https://github.com/njbrake) ([`d1b184e`](https://github.com/agent-of-empires/agent-of-empires/commit/d1b184eacc8d1cb9be485a0414a965a8b0887c39))
- **web:** Clear rate-limit banner when a session resumes to life in [#3097](https://github.com/agent-of-empires/agent-of-empires/pull/3097) by [@Seluj78](https://github.com/Seluj78) ([`ef8758b`](https://github.com/agent-of-empires/agent-of-empires/commit/ef8758b72704d0d4d8e2399e562b9c622d4c198b))
- **mcp:** Honor disabled Codex native servers in [#3066](https://github.com/agent-of-empires/agent-of-empires/pull/3066) by [@microHoffman](https://github.com/microHoffman) ([`fba065e`](https://github.com/agent-of-empires/agent-of-empires/commit/fba065eda2d7aea30b3dbf05f132ffe312faaed8))
- **serve:** Persist config-option mode picks to acp_mode_id in [#3092](https://github.com/agent-of-empires/agent-of-empires/pull/3092) by [@Seluj78](https://github.com/Seluj78) ([`21c6bd2`](https://github.com/agent-of-empires/agent-of-empires/commit/21c6bd26b7ea869f102cf556baa547fc865a1448))
- Disambiguate reused tool completion ids in [#3107](https://github.com/agent-of-empires/agent-of-empires/pull/3107) by [@gilbertl](https://github.com/gilbertl) ([`db94358`](https://github.com/agent-of-empires/agent-of-empires/commit/db94358261397aa31cc702409b425424605f7cca))
- **tmux:** Forward desktop/session env (DISPLAY, XDG_*) into sessions in [#3079](https://github.com/agent-of-empires/agent-of-empires/pull/3079) by [@njbrake](https://github.com/njbrake) ([`78fd4da`](https://github.com/agent-of-empires/agent-of-empires/commit/78fd4daebffb5ee8ad39e5fe44c11499e2766e03))
- **tui:** Single-click the active session to exit live mode in SelectOnly mode in [#3109](https://github.com/agent-of-empires/agent-of-empires/pull/3109) by [@njbrake](https://github.com/njbrake) ([`2b4221a`](https://github.com/agent-of-empires/agent-of-empires/commit/2b4221a08361b92bcbf99dbd03e465e87060ceaa))
- **tui:** Probe all missing agents in one login shell at startup in [#3111](https://github.com/agent-of-empires/agent-of-empires/pull/3111) by [@njbrake](https://github.com/njbrake) ([`1da94f1`](https://github.com/agent-of-empires/agent-of-empires/commit/1da94f1e06de0d85316c7d7009d536e15aab05c3))
- Build serve feature on FreeBSD where rlim_t is i64 in [#3100](https://github.com/agent-of-empires/agent-of-empires/pull/3100) by [@golodhrim](https://github.com/golodhrim) ([`9a35c30`](https://github.com/agent-of-empires/agent-of-empires/commit/9a35c30f7a8e596ea6b318b9580a64d3a676700d))
- **web:** Exclude trashed sessions from dashboard status summary in [#3115](https://github.com/agent-of-empires/agent-of-empires/pull/3115) by [@njbrake](https://github.com/njbrake) ([`ee6186c`](https://github.com/agent-of-empires/agent-of-empires/commit/ee6186c3571c87d2f4c3659da42bdefd345c05cc))
- **acp:** Pass configured Host Environment to structured workers in [#3113](https://github.com/agent-of-empires/agent-of-empires/pull/3113) by [@CoreInfusion](https://github.com/CoreInfusion) ([`a045ad3`](https://github.com/agent-of-empires/agent-of-empires/commit/a045ad37c21b4a3f9ab2a086cf808f6e96fbeee4))
- **web:** Flick momentum, scroll gain, and full-pane touch area for alt-screen agents on mobile in [#3116](https://github.com/agent-of-empires/agent-of-empires/pull/3116) by [@njbrake](https://github.com/njbrake) ([`5bac539`](https://github.com/agent-of-empires/agent-of-empires/commit/5bac5397baaf9d00fc70fe40c48cf3b45fb3d6af))
- **web:** Unstick suspended-session resume, drop 503 toast and draft re-fill in [#3098](https://github.com/agent-of-empires/agent-of-empires/pull/3098) by [@Seluj78](https://github.com/Seluj78) ([`f69379b`](https://github.com/agent-of-empires/agent-of-empires/commit/f69379b2a563e961da732e84ce8ce77841c40bde))
- **serve:** Persist thought-level picks so they survive a worker respawn in [#3134](https://github.com/agent-of-empires/agent-of-empires/pull/3134) by [@Seluj78](https://github.com/Seluj78) ([`a89a9fa`](https://github.com/agent-of-empires/agent-of-empires/commit/a89a9fa28e03b6c2e62499ca9bc1bfb6cf5eb820))
- **web:** Respect prefers-reduced-motion for entrance animations in [#3142](https://github.com/agent-of-empires/agent-of-empires/pull/3142) by [@njbrake](https://github.com/njbrake) ([`bff9f0d`](https://github.com/agent-of-empires/agent-of-empires/commit/bff9f0d795ca964ce85562d4dab1f9ee4161caf0))
- **tui:** Stop the live-send lock retry from stealing back after a takeover in [#3145](https://github.com/agent-of-empires/agent-of-empires/pull/3145) by [@njbrake](https://github.com/njbrake) ([`66a935a`](https://github.com/agent-of-empires/agent-of-empires/commit/66a935abaa64606857b20b4b426e3e7d2f9d104f))
- **web:** Stagger PWA cold-start paint and clear iOS keyboard bar over Send in [#3131](https://github.com/agent-of-empires/agent-of-empires/pull/3131) by [@njbrake](https://github.com/njbrake) ([`ea0136d`](https://github.com/agent-of-empires/agent-of-empires/commit/ea0136d91d3ff90f8d6210200d0e4b72d23eba82))
- **status:** Stop pi sessions from sticking on Running after a turn ends in [#3146](https://github.com/agent-of-empires/agent-of-empires/pull/3146) by [@njbrake](https://github.com/njbrake) ([`d23fc3d`](https://github.com/agent-of-empires/agent-of-empires/commit/d23fc3d0e5a2047b60aaf582514c41783e572894))
- **status:** Reconcile fresh idle hook writes against the pane for Claude in [#3147](https://github.com/agent-of-empires/agent-of-empires/pull/3147) by [@njbrake](https://github.com/njbrake) ([`cbdc1c4`](https://github.com/agent-of-empires/agent-of-empires/commit/cbdc1c4ef703a8bd20b0eb0983adcaff6306cfbc))
- **tests:** Make restart resume-failed test independent of CLAUDE_CONFIG_DIR in [#3149](https://github.com/agent-of-empires/agent-of-empires/pull/3149) by [@njbrake](https://github.com/njbrake) ([`76a6722`](https://github.com/agent-of-empires/agent-of-empires/commit/76a6722c1aeb9c73d7ff9622b7357a16eef6d1cd))
- **acp:** Drive a real conversation reset for codex /new in [#3132](https://github.com/agent-of-empires/agent-of-empires/pull/3132) by [@shixi-li](https://github.com/shixi-li) ([`6f25988`](https://github.com/agent-of-empires/agent-of-empires/commit/6f25988cb8c6f329fbec48c10ae23cb447c4dbf4))
- **acp:** Drive a real conversation reset for claude /clear so it survives a worker restart in [#3151](https://github.com/agent-of-empires/agent-of-empires/pull/3151) by [@Seluj78](https://github.com/Seluj78) ([`d333d79`](https://github.com/agent-of-empires/agent-of-empires/commit/d333d79d2eae2b4d2e21a15dd66ef8ae88140a3e))
- **cli:** Route fatal startup errors through the tracing sink in [#3150](https://github.com/agent-of-empires/agent-of-empires/pull/3150) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e3a746d`](https://github.com/agent-of-empires/agent-of-empires/commit/e3a746d6a0abbebe59aa20acadeed67808616697))


### Features

- **tui:** Refine structured chat hierarchy in [#2966](https://github.com/agent-of-empires/agent-of-empires/pull/2966) by [@amanzainal](https://github.com/amanzainal) ([`5ce23f4`](https://github.com/agent-of-empires/agent-of-empires/commit/5ce23f450479bb28fe70fb36c8f784f9c01fb440))
- Pin favorites to the top in every sort order in [#3064](https://github.com/agent-of-empires/agent-of-empires/pull/3064) by [@bjkim95](https://github.com/bjkim95) ([`0c71afa`](https://github.com/agent-of-empires/agent-of-empires/commit/0c71afa158240861f9f667a23860cb5bd526a140))
- Allow "Auto-name now" when smart rename is off in [#3058](https://github.com/agent-of-empires/agent-of-empires/pull/3058) by [@Seluj78](https://github.com/Seluj78) ([`5ddea3f`](https://github.com/agent-of-empires/agent-of-empires/commit/5ddea3f96a782791296f2c25b3b7a33943f60987))
- Add Oh My Pi (OMP) agent support in [#3073](https://github.com/agent-of-empires/agent-of-empires/pull/3073) by [@leowang-prism](https://github.com/leowang-prism) ([`849cc7e`](https://github.com/agent-of-empires/agent-of-empires/commit/849cc7e6858677847602f96e93be7fdc0528c117))
- **session:** Make per-session color labels optional via session.show_session_colors in [#3106](https://github.com/agent-of-empires/agent-of-empires/pull/3106) by [@Seluj78](https://github.com/Seluj78) ([`42fa8a2`](https://github.com/agent-of-empires/agent-of-empires/commit/42fa8a27f3996da471eef8d21bd3eef698a4c8dd))
- **web:** Inline Markdown viewer + Files pane in [#3090](https://github.com/agent-of-empires/agent-of-empires/pull/3090) by [@Seluj78](https://github.com/Seluj78) ([`e90025a`](https://github.com/agent-of-empires/agent-of-empires/commit/e90025a6ffdc75e20e09d1d0e70014fb1f242e52))



### New Contributors

- [@shixi-li](https://github.com/shixi-li) made their first contribution in [#3132](https://github.com/agent-of-empires/agent-of-empires/pull/3132)
- [@golodhrim](https://github.com/golodhrim) made their first contribution in [#3100](https://github.com/agent-of-empires/agent-of-empires/pull/3100)
- [@lucas-m-1](https://github.com/lucas-m-1) made their first contribution in [#3093](https://github.com/agent-of-empires/agent-of-empires/pull/3093)
- [@cwrau](https://github.com/cwrau) made their first contribution in [#3072](https://github.com/agent-of-empires/agent-of-empires/pull/3072)
- [@leowang-prism](https://github.com/leowang-prism) made their first contribution in [#3073](https://github.com/agent-of-empires/agent-of-empires/pull/3073)
- [@bjkim95](https://github.com/bjkim95) made their first contribution in [#3064](https://github.com/agent-of-empires/agent-of-empires/pull/3064)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.13.1...v1.13.2
## [1.13.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.13.1) - 2026-07-22



### Bug Fixes

- **tmux:** Don't latch Error status on a transient tmux-server hiccup in [#2865](https://github.com/agent-of-empires/agent-of-empires/pull/2865) by [@athal7](https://github.com/athal7) ([`c2e972f`](https://github.com/agent-of-empires/agent-of-empires/commit/c2e972fb525900b8802b884cafb34ff8d0b0bab3))
- **acp:** Keep silent-orphan watchdog from cancelling /compact in [#2900](https://github.com/agent-of-empires/agent-of-empires/pull/2900) by [@Seluj78](https://github.com/Seluj78) ([`5b1f27d`](https://github.com/agent-of-empires/agent-of-empires/commit/5b1f27d679c6f691a03f985d955751552e41dc05))
- **acp:** Emit terminal Stopped for a cleanly-completed adopted turn in [#2901](https://github.com/agent-of-empires/agent-of-empires/pull/2901) by [@Seluj78](https://github.com/Seluj78) ([`7803b25`](https://github.com/agent-of-empires/agent-of-empires/commit/7803b25451bc836ad40ad9ad9d5efad11de83764))
- **tui:** Debounce live VT sampling across multi-chunk repaints in [#2906](https://github.com/agent-of-empires/agent-of-empires/pull/2906) by [@njbrake](https://github.com/njbrake) ([`068e70c`](https://github.com/agent-of-empires/agent-of-empires/commit/068e70cffe2802776ec4658b53cc4755945ec178))
- **tui:** Seed live VT cursor from tmux, not end-of-content in [#2907](https://github.com/agent-of-empires/agent-of-empires/pull/2907) by [@njbrake](https://github.com/njbrake) ([`4f52d75`](https://github.com/agent-of-empires/agent-of-empires/commit/4f52d75c332a9a585ad4fc8a6dde3da26cd76e18))
- **tui:** Forward sandboxed agent's OSC 52 copy to the host clipboard in live-send in [#2905](https://github.com/agent-of-empires/agent-of-empires/pull/2905) by [@njbrake](https://github.com/njbrake) ([`5144d97`](https://github.com/agent-of-empires/agent-of-empires/commit/5144d97f9991b171e2ab589860b63cfc6a476095))
- **status:** Recover Claude sessions stuck on Running after a silent turn-end in [#2909](https://github.com/agent-of-empires/agent-of-empires/pull/2909) by [@njbrake](https://github.com/njbrake) ([`3230106`](https://github.com/agent-of-empires/agent-of-empires/commit/323010686ed347ab5d99111edfa68f73ae78b3a5))
- **vt:** Heal dead channels, seed DECCKM, cache sample assembly in [#2911](https://github.com/agent-of-empires/agent-of-empires/pull/2911) by [@njbrake](https://github.com/njbrake) ([`90855a5`](https://github.com/agent-of-empires/agent-of-empires/commit/90855a59360f46652786a49f54a56df002d8ef98))
- **status:** Stop flapping Claude sessions parked on background agents in [#2915](https://github.com/agent-of-empires/agent-of-empires/pull/2915) by [@njbrake](https://github.com/njbrake) ([`c63d573`](https://github.com/agent-of-empires/agent-of-empires/commit/c63d5737c7ca3ab1e2a320f5e402008cc677e35d))
- **status:** Recover silent stops in bypass-permissions mode in [#2919](https://github.com/agent-of-empires/agent-of-empires/pull/2919) by [@njbrake](https://github.com/njbrake) ([`ebcb182`](https://github.com/agent-of-empires/agent-of-empires/commit/ebcb182f4d3f6f42c6bb11ed32991e5082c25164))
- **tui:** Surface delete failures and live status on trashed/archived rows in [#2912](https://github.com/agent-of-empires/agent-of-empires/pull/2912) by [@njbrake](https://github.com/njbrake) ([`340d8b7`](https://github.com/agent-of-empires/agent-of-empires/commit/340d8b741f7ef0d43e4aa3905703c37d0f7dbc5a))
- **acp:** Make structured view sandbox-aware for the ACP version gate in [#2913](https://github.com/agent-of-empires/agent-of-empires/pull/2913) by [@njbrake](https://github.com/njbrake) ([`d259d42`](https://github.com/agent-of-empires/agent-of-empires/commit/d259d421c97c3e446733fe07bea3a625d01ea4c5))
- **session:** Close the cross-process holes behind same-cwd sid clobbering (#2858) in [#2921](https://github.com/agent-of-empires/agent-of-empires/pull/2921) by [@simon-spektrum](https://github.com/simon-spektrum) ([`63a95a9`](https://github.com/agent-of-empires/agent-of-empires/commit/63a95a931c11e6a5b2d014edae7140209e0c3e65))
- **trash:** Stop the sandbox container when a session is trashed in [#2924](https://github.com/agent-of-empires/agent-of-empires/pull/2924) by [@njbrake](https://github.com/njbrake) ([`3f42e07`](https://github.com/agent-of-empires/agent-of-empires/commit/3f42e07bb8f6fb875e67f289b5eaf636075c95a8))
- **tui:** Stop trashing from freezing the TUI on the container stop in [#2930](https://github.com/agent-of-empires/agent-of-empires/pull/2930) by [@njbrake](https://github.com/njbrake) ([`5c90f7b`](https://github.com/agent-of-empires/agent-of-empires/commit/5c90f7bd07e81cd2eae046253eac3fffe5f75559))
- **tui:** Scope unread marker and Stop action to the correct view in [#2931](https://github.com/agent-of-empires/agent-of-empires/pull/2931) by [@njbrake](https://github.com/njbrake) ([`a78884a`](https://github.com/agent-of-empires/agent-of-empires/commit/a78884acf42e85d72068cdde5cdea14c1491c837))
- **web:** Stop touch drags from panning the page over a full-screen mouse agent in [#2933](https://github.com/agent-of-empires/agent-of-empires/pull/2933) by [@njbrake](https://github.com/njbrake) ([`20cc821`](https://github.com/agent-of-empires/agent-of-empires/commit/20cc8217a46aab28de399f825e3fd1f5e51903c3))
- **vt:** Bracket the seed capture with agreeing state probes in [#2934](https://github.com/agent-of-empires/agent-of-empires/pull/2934) by [@njbrake](https://github.com/njbrake) ([`9f41f12`](https://github.com/agent-of-empires/agent-of-empires/commit/9f41f12e9ac28435fe04f3791ee2ff25aac6cd3e))
- **status:** Stop Claude AskUserQuestion sessions from showing as Running in [#2937](https://github.com/agent-of-empires/agent-of-empires/pull/2937) by [@njbrake](https://github.com/njbrake) ([`935069b`](https://github.com/agent-of-empires/agent-of-empires/commit/935069be36b7f7c8bf399ceebe434127e00662d5))
- **trash:** Reap locked worktree entries so permanent-delete doesn't strand the branch in [#2938](https://github.com/agent-of-empires/agent-of-empires/pull/2938) by [@njbrake](https://github.com/njbrake) ([`463a4f0`](https://github.com/agent-of-empires/agent-of-empires/commit/463a4f03b31b9b101dc9f237b1770578ea04bab1))
- **tui:** Forward Ctrl+C to the agent in live mode instead of quitting in [#2939](https://github.com/agent-of-empires/agent-of-empires/pull/2939) by [@njbrake](https://github.com/njbrake) ([`badf129`](https://github.com/agent-of-empires/agent-of-empires/commit/badf1298bd64e7c64386e8dd5382eb4803f988f8))
- **status:** Clear stuck Waiting when an agent's prompt is Esc-cancelled in [#2941](https://github.com/agent-of-empires/agent-of-empires/pull/2941) by [@njbrake](https://github.com/njbrake) ([`1ccfbeb`](https://github.com/agent-of-empires/agent-of-empires/commit/1ccfbebdc1d559986868c8fef902c775b7eb3a35))
- **tests:** Make update_status_with_metadata tests tmux-independent in [#2942](https://github.com/agent-of-empires/agent-of-empires/pull/2942) by [@njbrake](https://github.com/njbrake) ([`70d7886`](https://github.com/agent-of-empires/agent-of-empires/commit/70d78864af638f6506126e0a7e9fc6f758e13487))
- **status:** Stop typed-but-unsubmitted input from flapping a working Claude session to Idle in [#2944](https://github.com/agent-of-empires/agent-of-empires/pull/2944) by [@njbrake](https://github.com/njbrake) ([`5928821`](https://github.com/agent-of-empires/agent-of-empires/commit/59288210a3e7edf08f33f58275ec03d39f79e96f))
- **trash:** Stop a raced restore from stranding a sandboxed worktree in the holding area in [#2945](https://github.com/agent-of-empires/agent-of-empires/pull/2945) by [@njbrake](https://github.com/njbrake) ([`60fbd05`](https://github.com/agent-of-empires/agent-of-empires/commit/60fbd05cef10e444cbac8bcbc0e82c377a1886af))
- **server:** Atomic DELETE /api/workspaces endpoint for multi-session workspace delete in [#2971](https://github.com/agent-of-empires/agent-of-empires/pull/2971) by [@Seluj78](https://github.com/Seluj78) ([`396c56f`](https://github.com/agent-of-empires/agent-of-empires/commit/396c56fcbc084a1537a3524bbeae962dba2f2181))
- **tui:** Debounce passive preview resize so toast frames stop jolting the agent pane in [#3005](https://github.com/agent-of-empires/agent-of-empires/pull/3005) by [@njbrake](https://github.com/njbrake) ([`40aade7`](https://github.com/agent-of-empires/agent-of-empires/commit/40aade7215e844d2387aa06ad0ffda61a897b8c7))
- Fix local TUI discovery for remote daemons in [#2995](https://github.com/agent-of-empires/agent-of-empires/pull/2995) by [@amanzainal](https://github.com/amanzainal) ([`0cd5e9b`](https://github.com/agent-of-empires/agent-of-empires/commit/0cd5e9b2a2aaae37db83987eb43abe7c4d88326b))
- **tui:** Eliminate residual live-entry blip and cross-process vt pipe fighting in [#3010](https://github.com/agent-of-empires/agent-of-empires/pull/3010) by [@njbrake](https://github.com/njbrake) ([`acaa425`](https://github.com/agent-of-empires/agent-of-empires/commit/acaa4256eedba28c3e4cfe98e865accaccffb6e7))
- **tui:** Make PluginPoll pub(crate) to silence private_interfaces warning in [#3012](https://github.com/agent-of-empires/agent-of-empires/pull/3012) by [@njbrake](https://github.com/njbrake) ([`f441974`](https://github.com/agent-of-empires/agent-of-empires/commit/f441974c85d707ae2f91b4716bc85dbf3efa4181))
- **tui:** Freeze the live preview while reading scrollback or selecting in [#3011](https://github.com/agent-of-empires/agent-of-empires/pull/3011) by [@njbrake](https://github.com/njbrake) ([`c82f2a7`](https://github.com/agent-of-empires/agent-of-empires/commit/c82f2a70d977b17daa9a8dc56e7ade59ab171a98))
- **recovery:** Skip resume when the agent is alive on an orphaned tmux server (#2994) in [#3006](https://github.com/agent-of-empires/agent-of-empires/pull/3006) by [@njbrake](https://github.com/njbrake) ([`acfbe4b`](https://github.com/agent-of-empires/agent-of-empires/commit/acfbe4bcad8c76b1405d952c0f50d6a306e5d273))
- **recovery:** Clock-stable per-boot id for the recovery ledger in [#3013](https://github.com/agent-of-empires/agent-of-empires/pull/3013) by [@jerome-benoit](https://github.com/jerome-benoit) ([`93ef540`](https://github.com/agent-of-empires/agent-of-empires/commit/93ef540dea2434ab14c844cb368f2ecb9eab2aa9))
- **sandbox:** Copy ~/.claude/hooks into the container (#3014) in [#3015](https://github.com/agent-of-empires/agent-of-empires/pull/3015) by [@njbrake](https://github.com/njbrake) ([`af75eb2`](https://github.com/agent-of-empires/agent-of-empires/commit/af75eb29d03cb51a299abfaeffb134a10ad5935d))
- **acp:** Honor auto-approve for Codex structured sessions in [#3002](https://github.com/agent-of-empires/agent-of-empires/pull/3002) by [@amanzainal](https://github.com/amanzainal) ([`1ea97b6`](https://github.com/agent-of-empires/agent-of-empires/commit/1ea97b632a6a03ca8c48ad1caa0574dad4ca6ab3))
- **tui:** Stop per-frame capture-pane fork for alternate-screen live view in [#3016](https://github.com/agent-of-empires/agent-of-empires/pull/3016) by [@njbrake](https://github.com/njbrake) ([`ba33c04`](https://github.com/agent-of-empires/agent-of-empires/commit/ba33c04e1076b33ad1279db350187e1a47f21e77))
- **tui:** Gate "Switch to structured" on the structured-view opt-in in [#3029](https://github.com/agent-of-empires/agent-of-empires/pull/3029) by [@njbrake](https://github.com/njbrake) ([`0f40ea2`](https://github.com/agent-of-empires/agent-of-empires/commit/0f40ea24e1a19a8a62f34d3e94aedfed690dcbc8))
- **acp:** Retire leftover cockpit terminology in [#3027](https://github.com/agent-of-empires/agent-of-empires/pull/3027) by [@Shaurya2k06](https://github.com/Shaurya2k06) ([`ce9f729`](https://github.com/agent-of-empires/agent-of-empires/commit/ce9f729713748476a990064102999f98f84284d1))
- **tui:** Stop committed search from shadowing Shift+N (new session) in [#3040](https://github.com/agent-of-empires/agent-of-empires/pull/3040) by [@njbrake](https://github.com/njbrake) ([`dda63cd`](https://github.com/agent-of-empires/agent-of-empires/commit/dda63cd9b603dc15302e85db0aeefa45410eb8b2))
- **tui:** Keep the status spinner status-colored on search matches in [#3041](https://github.com/agent-of-empires/agent-of-empires/pull/3041) by [@njbrake](https://github.com/njbrake) ([`e66d7f0`](https://github.com/agent-of-empires/agent-of-empires/commit/e66d7f019b1f19967da024afa9e0f38cd581a0ac))
- **smart-rename:** Stop titling terminal sessions after the CLI startup banner in [#3055](https://github.com/agent-of-empires/agent-of-empires/pull/3055) by [@njbrake](https://github.com/njbrake) ([`f6b56b2`](https://github.com/agent-of-empires/agent-of-empires/commit/f6b56b265a89df8e2d3e2fcdec10870590a9534a))
- **containers:** Recognize apple container inspect not-found wording in [#3036](https://github.com/agent-of-empires/agent-of-empires/pull/3036) by [@athal7](https://github.com/athal7) ([`0ec2420`](https://github.com/agent-of-empires/agent-of-empires/commit/0ec2420b0eda829267343a6e7c75d3d66de17003))
- **tui:** Route paste to dialogs opened over live-send instead of the pane in [#3060](https://github.com/agent-of-empires/agent-of-empires/pull/3060) by [@dongwook-chan](https://github.com/dongwook-chan) ([`ffb6182`](https://github.com/agent-of-empires/agent-of-empires/commit/ffb618210eeeead91993bbda6f1ba46ebe1b3819))
- **acp:** Reject deprecated Codex adapter in [#2965](https://github.com/agent-of-empires/agent-of-empires/pull/2965) by [@amanzainal](https://github.com/amanzainal) ([`d5dc18c`](https://github.com/agent-of-empires/agent-of-empires/commit/d5dc18c8d66f75bc24c829588181eb54efb4f692))


### Features

- **website:** Redesign homepage, add TUI/Web/CityHall pages in [#2895](https://github.com/agent-of-empires/agent-of-empires/pull/2895) by [@njbrake](https://github.com/njbrake) ([`11cf0bd`](https://github.com/agent-of-empires/agent-of-empires/commit/11cf0bd22782811e9847ee311ec6209d8acb7826))
- **tui:** Forward bare mouse motion to hover-capable agents in live preview in [#2904](https://github.com/agent-of-empires/agent-of-empires/pull/2904) by [@njbrake](https://github.com/njbrake) ([`42bcd61`](https://github.com/agent-of-empires/agent-of-empires/commit/42bcd61d0d538374331d0be10b807e7dfa924a2c))
- **tui:** Pin Trash/Archived to a footer shelf with bulk actions in [#2908](https://github.com/agent-of-empires/agent-of-empires/pull/2908) by [@njbrake](https://github.com/njbrake) ([`e5ae6cb`](https://github.com/agent-of-empires/agent-of-empires/commit/e5ae6cb2b1065975329cdf202faf7b6c7d8d9b0e))
- **tmux:** Settings-backed VT live toggle (replaces AOE_VT_LIVE) in [#2910](https://github.com/agent-of-empires/agent-of-empires/pull/2910) by [@njbrake](https://github.com/njbrake) ([`de086d0`](https://github.com/agent-of-empires/agent-of-empires/commit/de086d0be1af9948178137cbaabe97c50a0af75c))
- **tui:** Highlight Trash/Archived shelf folders like regular folders in [#2922](https://github.com/agent-of-empires/agent-of-empires/pull/2922) by [@njbrake](https://github.com/njbrake) ([`02231e8`](https://github.com/agent-of-empires/agent-of-empires/commit/02231e8958b9a7c29abe580975c904f5e70e1afb))
- **tui:** Native structured view parity: input, home preview, create/switch (#1965), modes, answers, richer rendering in [#2923](https://github.com/agent-of-empires/agent-of-empires/pull/2923) by [@njbrake](https://github.com/njbrake) ([`dffb522`](https://github.com/agent-of-empires/agent-of-empires/commit/dffb5228283bcdc0066819904c9d612af446efd3))
- **agents:** Add Kimi Code (Moonshot AI) support in [#2929](https://github.com/agent-of-empires/agent-of-empires/pull/2929) by [@njbrake](https://github.com/njbrake) ([`c3d492b`](https://github.com/agent-of-empires/agent-of-empires/commit/c3d492b661e186ead98e7aceab7e185f3dae296d))
- **tui:** Full plugin lifecycle in the TUI manager (install, uninstall, re-approve, live daemon reconcile, editable settings) in [#2928](https://github.com/agent-of-empires/agent-of-empires/pull/2928) by [@njbrake](https://github.com/njbrake) ([`5739056`](https://github.com/agent-of-empires/agent-of-empires/commit/573905611755df8ae4c756fee7340efa134124da))
- **tui:** Permanent settings search bar with jump popup + list-edit fixes in [#2935](https://github.com/agent-of-empires/agent-of-empires/pull/2935) by [@njbrake](https://github.com/njbrake) ([`98cc23d`](https://github.com/agent-of-empires/agent-of-empires/commit/98cc23d53b3df9c3e537d9c59a7478a5cab17b9c))
- **tui:** Mouse scroll, scrollbar grab-drag, and click-to-toggle in Settings in [#2940](https://github.com/agent-of-empires/agent-of-empires/pull/2940) by [@njbrake](https://github.com/njbrake) ([`011e881`](https://github.com/agent-of-empires/agent-of-empires/commit/011e8814b94d1b6fc43cee0e87f7af4eab73361d))
- **server:** Prevent OS sleep while sessions are active (#2733) in [#2916](https://github.com/agent-of-empires/agent-of-empires/pull/2916) by [@jerome-benoit](https://github.com/jerome-benoit) ([`17d4fcd`](https://github.com/agent-of-empires/agent-of-empires/commit/17d4fcd11785d9dbc2bc2e4a01d55cea401665ef))
- **tui:** Native-feeling structured view in the home preview pane in [#2946](https://github.com/agent-of-empires/agent-of-empires/pull/2946) by [@njbrake](https://github.com/njbrake) ([`4e09031`](https://github.com/agent-of-empires/agent-of-empires/commit/4e090314889c080f1b72b63e43ec1566db3e871a))
- **trash:** Track the teardown as a first-class claimed operation in [#2961](https://github.com/agent-of-empires/agent-of-empires/pull/2961) by [@njbrake](https://github.com/njbrake) ([`2b99898`](https://github.com/agent-of-empires/agent-of-empires/commit/2b9989876a09e8182ccae6b40bbc7087af323229))
- **aoe-agent:** Persist and reload conversation transcript for load_session in [#2962](https://github.com/agent-of-empires/agent-of-empires/pull/2962) by [@Seluj78](https://github.com/Seluj78) ([`90e6386`](https://github.com/agent-of-empires/agent-of-empires/commit/90e638609eb9394ccbca51a6daabb6c20f49824a))
- **web:** Sidebar attention badges and jump-to-next-attention shortcut in [#2963](https://github.com/agent-of-empires/agent-of-empires/pull/2963) by [@Seluj78](https://github.com/Seluj78) ([`20cca5d`](https://github.com/agent-of-empires/agent-of-empires/commit/20cca5de90ad351844e6898e57531ca30a2cabc9))
- **status:** Distinguish idle-dormant structured sessions from a deliberate stop in [#2968](https://github.com/agent-of-empires/agent-of-empires/pull/2968) by [@Seluj78](https://github.com/Seluj78) ([`acbb198`](https://github.com/agent-of-empires/agent-of-empires/commit/acbb198033107b20a0663efca4949c2c2d9a7dbb))
- **session:** Preassign opencode session ids via POST /api/session in [#2981](https://github.com/agent-of-empires/agent-of-empires/pull/2981) by [@Seluj78](https://github.com/Seluj78) ([`09287b4`](https://github.com/agent-of-empires/agent-of-empires/commit/09287b4df5e234945412d3a31bd68cd0266d7454))
- **plugin:** Plugin-host session API for out-of-process session-driving plugins (#2897) in [#2920](https://github.com/agent-of-empires/agent-of-empires/pull/2920) by [@Seluj78](https://github.com/Seluj78) ([`21d8b60`](https://github.com/agent-of-empires/agent-of-empires/commit/21d8b60f43005ecc20c8ca82e699428a058ac315))
- **plugin:** Execute plugin commands from the TUI plus the action-less worker path in [#2967](https://github.com/agent-of-empires/agent-of-empires/pull/2967) by [@Seluj78](https://github.com/Seluj78) ([`bfc2a75`](https://github.com/agent-of-empires/agent-of-empires/commit/bfc2a750d688eee209b013f61bf4867b41c2fa00))
- **acp:** Keep claude context when switching structured view to terminal in [#2972](https://github.com/agent-of-empires/agent-of-empires/pull/2972) by [@Seluj78](https://github.com/Seluj78) ([`37606f6`](https://github.com/agent-of-empires/agent-of-empires/commit/37606f6bbfdb7eb5519a73c1c4b87c85a38455ac))
- **cli:** Make aoe serve not-found when the aoe.web plugin is disabled in [#2974](https://github.com/agent-of-empires/agent-of-empires/pull/2974) by [@Seluj78](https://github.com/Seluj78) ([`fdc6e90`](https://github.com/agent-of-empires/agent-of-empires/commit/fdc6e9019c8dfa3553f35043c9bca272cfc6f528))
- **session:** Smart-rename terminal (non-ACP) sessions from their first turn in [#2973](https://github.com/agent-of-empires/agent-of-empires/pull/2973) by [@Seluj78](https://github.com/Seluj78) ([`c4222d3`](https://github.com/agent-of-empires/agent-of-empires/commit/c4222d3d8225fc25955e5ab8eac0343c8970475e))
- **plugin:** Add settings-page full-page UiSlot with web renderer and settings-nav mount in [#2989](https://github.com/agent-of-empires/agent-of-empires/pull/2989) by [@Seluj78](https://github.com/Seluj78) ([`5ca7e1c`](https://github.com/agent-of-empires/agent-of-empires/commit/5ca7e1ce52d49300017674500317f0ab09cf3b13))
- **plugins:** Add tool-card-badge UI slot for MCP and skill cards in [#2991](https://github.com/agent-of-empires/agent-of-empires/pull/2991) by [@Seluj78](https://github.com/Seluj78) ([`f9975f4`](https://github.com/agent-of-empires/agent-of-empires/commit/f9975f4b57cf63a430740e5ac50b4702f22ade39))
- **plugin:** Add MCP host RPCs and config.read/write capabilities in [#2992](https://github.com/agent-of-empires/agent-of-empires/pull/2992) by [@Seluj78](https://github.com/Seluj78) ([`864cc00`](https://github.com/agent-of-empires/agent-of-empires/commit/864cc00be5b181cf963c855df9ea602554fbd5e2))
- **plugins:** Installed-agent picker filter, ACP catalog probe, optional/multi project sessions in [#3021](https://github.com/agent-of-empires/agent-of-empires/pull/3021) by [@Seluj78](https://github.com/Seluj78) ([`0c74447`](https://github.com/agent-of-empires/agent-of-empires/commit/0c744475f19ff9a48346b4b786d0cb55362255a8))
- **web:** Clarify background-agents pane scope (async-only + inline hint) in [#3020](https://github.com/agent-of-empires/agent-of-empires/pull/3020) by [@Seluj78](https://github.com/Seluj78) ([`09195d9`](https://github.com/agent-of-empires/agent-of-empires/commit/09195d9f84aeb3d1eccd782e674bcca3f1161ebf))
- **plugins:** Sandbox flag on sessions.create and multiline settings fields in [#3030](https://github.com/agent-of-empires/agent-of-empires/pull/3030) by [@Seluj78](https://github.com/Seluj78) ([`4543507`](https://github.com/agent-of-empires/agent-of-empires/commit/45435077e9a1d3df85daa152e6e6d4d41ea5f9ab))
- **plugin:** Add skills model and skills.*/fs.* host RPCs (#2984) in [#2993](https://github.com/agent-of-empires/agent-of-empires/pull/2993) by [@Seluj78](https://github.com/Seluj78) ([`b753e71`](https://github.com/agent-of-empires/agent-of-empires/commit/b753e718f9a205289b3318787a7c59fd267f4d8f))
- **cli:** Add substrate-agnostic `aoe ps` runtime view in [#3018](https://github.com/agent-of-empires/agent-of-empires/pull/3018) by [@jerome-benoit](https://github.com/jerome-benoit) ([`a83e226`](https://github.com/agent-of-empires/agent-of-empires/commit/a83e226e6d10fe6f5c32366ed259a41f0a6e450a))
- Pin a cheap model for smart-rename one-shot title calls in [#3017](https://github.com/agent-of-empires/agent-of-empires/pull/3017) by [@jerome-benoit](https://github.com/jerome-benoit) ([`22a078d`](https://github.com/agent-of-empires/agent-of-empires/commit/22a078d3b3f659272b351a8cd04e20dc9665cb45))
- **acp:** Runner-side control channel with native turn-complete (#1054 Phase A) in [#2975](https://github.com/agent-of-empires/agent-of-empires/pull/2975) by [@Seluj78](https://github.com/Seluj78) ([`85aee36`](https://github.com/agent-of-empires/agent-of-empires/commit/85aee3662f32c315ea0c5c023d6f6887b0965109))
- **tui:** Keep the search bar visible after committing a search in [#3042](https://github.com/agent-of-empires/agent-of-empires/pull/3042) by [@njbrake](https://github.com/njbrake) ([`432120c`](https://github.com/agent-of-empires/agent-of-empires/commit/432120c57226f24de2bc6f742cc632882e452e22))
- **web:** Add per-panel auto-open toggles for dashboard panes in [#3057](https://github.com/agent-of-empires/agent-of-empires/pull/3057) by [@Seluj78](https://github.com/Seluj78) ([`682c0c0`](https://github.com/agent-of-empires/agent-of-empires/commit/682c0c00911eabcf5684c4d5ce6d6a01a8e1a760))
- **acp:** Runner owns the ACP handshake and turn over v2 control channel (#2976) in [#3056](https://github.com/agent-of-empires/agent-of-empires/pull/3056) by [@Seluj78](https://github.com/Seluj78) ([`a168e95`](https://github.com/agent-of-empires/agent-of-empires/commit/a168e956f1785165f0192fcb4e536ba53103bc87))


### Other

- Merge pull request #3063 from agent-of-empires/release-staging/v1.13.1 in [#3063](https://github.com/agent-of-empires/agent-of-empires/pull/3063) by [@njbrake](https://github.com/njbrake) ([`1da8f46`](https://github.com/agent-of-empires/agent-of-empires/commit/1da8f461e83b98b395eafa820938891578a64838))



### New Contributors

- [@dongwook-chan](https://github.com/dongwook-chan) made their first contribution in [#3060](https://github.com/agent-of-empires/agent-of-empires/pull/3060)
- [@Shaurya2k06](https://github.com/Shaurya2k06) made their first contribution in [#3027](https://github.com/agent-of-empires/agent-of-empires/pull/3027)
- [@simon-spektrum](https://github.com/simon-spektrum) made their first contribution in [#2921](https://github.com/agent-of-empires/agent-of-empires/pull/2921)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.13.0...v1.13.1
## [1.13.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.13.0) - 2026-07-16



### Bug Fixes

- **containers:** Promote does_container_exist to caller-driven tri-state (closes #2654) in [#2719](https://github.com/agent-of-empires/agent-of-empires/pull/2719) by [@jerome-benoit](https://github.com/jerome-benoit) ([`21ad248`](https://github.com/agent-of-empires/agent-of-empires/commit/21ad2481ee470c36a4c622c66894bf1d8d6735a9))
- **session:** Eliminate spurious restamp seed and IdleField ambiguity (#2697 review) in [#2729](https://github.com/agent-of-empires/agent-of-empires/pull/2729) by [@jerome-benoit](https://github.com/jerome-benoit) ([`334f50c`](https://github.com/agent-of-empires/agent-of-empires/commit/334f50c20592403fad2bde68aed60d5cd0608328))
- **acp:** Persist model pick so respawn keeps it in [#2771](https://github.com/agent-of-empires/agent-of-empires/pull/2771) by [@Seluj78](https://github.com/Seluj78) ([`441b283`](https://github.com/agent-of-empires/agent-of-empires/commit/441b2832c29517636ab37db9af9420001f1cc191))
- **acp:** Latch context-window size so the composer stops flickering 200k to 1M in [#2774](https://github.com/agent-of-empires/agent-of-empires/pull/2774) by [@Seluj78](https://github.com/Seluj78) ([`627ee92`](https://github.com/agent-of-empires/agent-of-empires/commit/627ee9290432f7ebf0185ec8647685933fbe40db))
- **acp:** Send client_info in initialize request to satisfy strict agent backends in [#2770](https://github.com/agent-of-empires/agent-of-empires/pull/2770) by [@Seluj78](https://github.com/Seluj78) ([`c3328cd`](https://github.com/agent-of-empires/agent-of-empires/commit/c3328cd95a7af47e2dacec6cf05f85c728350d37))
- **plugin:** Recover and observe stopped plugin workers without a daemon restart in [#2773](https://github.com/agent-of-empires/agent-of-empires/pull/2773) by [@Seluj78](https://github.com/Seluj78) ([`119570f`](https://github.com/agent-of-empires/agent-of-empires/commit/119570f7c6694a513eff3a135f2ea4036356d390))
- **serve:** Stop the live-session pane re-assert loop that flickers the cursor (#2766) in [#2772](https://github.com/agent-of-empires/agent-of-empires/pull/2772) by [@Seluj78](https://github.com/Seluj78) ([`188b09d`](https://github.com/agent-of-empires/agent-of-empires/commit/188b09d97e9cf93d502d583c1c93672d9a0cba7f))
- **tui:** Make w skip snoozed sessions when jumping to next attention in [#2750](https://github.com/agent-of-empires/agent-of-empires/pull/2750) by [@athal7](https://github.com/athal7) ([`6267148`](https://github.com/agent-of-empires/agent-of-empires/commit/6267148cfe43f713561239e84e727fb4b344faef))
- **web:** Align live terminal enter chords in [#2765](https://github.com/agent-of-empires/agent-of-empires/pull/2765) by [@SYU8384](https://github.com/SYU8384) ([`24129a5`](https://github.com/agent-of-empires/agent-of-empires/commit/24129a5ae4c76f5182601d2c472c74b9b6484c7f))
- **config:** Follow symlinks when saving the global config in [#2785](https://github.com/agent-of-empires/agent-of-empires/pull/2785) by [@Seluj78](https://github.com/Seluj78) ([`66a0de9`](https://github.com/agent-of-empires/agent-of-empires/commit/66a0de9402966e337274770f3a26393a9b83b976))
- **tui:** Render structured tool paths repo-relative in [#2797](https://github.com/agent-of-empires/agent-of-empires/pull/2797) by [@Seluj78](https://github.com/Seluj78) ([`f7640fc`](https://github.com/agent-of-empires/agent-of-empires/commit/f7640fc12c07344c2839a8e7f01f87180918fd7e))
- **acp:** Warn about stale adapters on serve startup in [#2799](https://github.com/agent-of-empires/agent-of-empires/pull/2799) by [@Seluj78](https://github.com/Seluj78) ([`06276b7`](https://github.com/agent-of-empires/agent-of-empires/commit/06276b7cea9288b24fae2e1d551b06cb73f190fa))
- **acp:** Anchor tool-group card id to first child so it stops re-folding in [#2807](https://github.com/agent-of-empires/agent-of-empires/pull/2807) by [@Seluj78](https://github.com/Seluj78) ([`f5320a9`](https://github.com/agent-of-empires/agent-of-empires/commit/f5320a9cad1107983ca5a8d8829e7c87ea73c949))
- **acp:** Honor structured-view acp_defaults (model + effort) on aoe add and reconciler respawns in [#2809](https://github.com/agent-of-empires/agent-of-empires/pull/2809) by [@Seluj78](https://github.com/Seluj78) ([`dfa1f4a`](https://github.com/agent-of-empires/agent-of-empires/commit/dfa1f4a87ec2a90d502d5ac13195cf3431a7518d))
- **web:** Gray out current agent in switch-agent modal in [#2810](https://github.com/agent-of-empires/agent-of-empires/pull/2810) by [@Seluj78](https://github.com/Seluj78) ([`9e204c7`](https://github.com/agent-of-empires/agent-of-empires/commit/9e204c7fa440ef3e2c826f5a3d126dd243fbdf4b))
- **session:** Launch empty Claude threads fresh-pinned instead of a doomed --resume in [#2700](https://github.com/agent-of-empires/agent-of-empires/pull/2700) by [@Eric162](https://github.com/Eric162) ([`b882260`](https://github.com/agent-of-empires/agent-of-empires/commit/b882260284cd363d1e9694540b5925cb80eb33cd))
- **acp:** Treat CapacityFull as a first-class transient (refund budget, retry, no orphan) (#1027) in [#2782](https://github.com/agent-of-empires/agent-of-empires/pull/2782) by [@jerome-benoit](https://github.com/jerome-benoit) ([`7580fe3`](https://github.com/agent-of-empires/agent-of-empires/commit/7580fe399936657a3f798dd4c755adde8a070415))
- **test:** Stop home-isolation helpers leaking XDG config in [#2786](https://github.com/agent-of-empires/agent-of-empires/pull/2786) by [@athal7](https://github.com/athal7) ([`2a7865d`](https://github.com/agent-of-empires/agent-of-empires/commit/2a7865d5bb0e662729d83b92d19be06b49ab9a38))
- **tui:** Stop Copilot session spinner spinning after the turn ends in [#2816](https://github.com/agent-of-empires/agent-of-empires/pull/2816) by [@Seluj78](https://github.com/Seluj78) ([`855a009`](https://github.com/agent-of-empires/agent-of-empires/commit/855a009b2a75a1b903e6703c2d0e60d9c5fa59f9))
- **web:** End the first-run tour on dismiss instead of stranding the scrim in [#2820](https://github.com/agent-of-empires/agent-of-empires/pull/2820) by [@Seluj78](https://github.com/Seluj78) ([`e8f55ef`](https://github.com/agent-of-empires/agent-of-empires/commit/e8f55ef974bdcaa276cdc9411bd011d6c6ef6a7c))
- Retain bounded live terminal scrollback in [#2813](https://github.com/agent-of-empires/agent-of-empires/pull/2813) by [@SYU8384](https://github.com/SYU8384) ([`51b3566`](https://github.com/agent-of-empires/agent-of-empires/commit/51b35669c13ede3daec84a2269b85fc925135e55))
- **session:** Durable cross-process purge claim to close the purge/restore race (#2541) in [#2780](https://github.com/agent-of-empires/agent-of-empires/pull/2780) by [@jerome-benoit](https://github.com/jerome-benoit) ([`1c8d94f`](https://github.com/agent-of-empires/agent-of-empires/commit/1c8d94f2b773506a60cdf4881d8bf2241a76bf29))
- **web:** Prevent live terminal bottom-scroll blackout in [#2776](https://github.com/agent-of-empires/agent-of-empires/pull/2776) by [@SYU8384](https://github.com/SYU8384) ([`03d1560`](https://github.com/agent-of-empires/agent-of-empires/commit/03d1560932767390db55e0ef62bbea83be53781f))
- **web:** Insert soft newline on Shift+Enter in live terminal in [#2823](https://github.com/agent-of-empires/agent-of-empires/pull/2823) by [@njbrake](https://github.com/njbrake) ([`996f52c`](https://github.com/agent-of-empires/agent-of-empires/commit/996f52cde4fd0aa8aa0e053d62671c1e6af2f1a7))
- **tui:** Skip pre-draw cursor hide during live-send to stop flicker in [#2825](https://github.com/agent-of-empires/agent-of-empires/pull/2825) by [@athal7](https://github.com/athal7) ([`38547b0`](https://github.com/agent-of-empires/agent-of-empires/commit/38547b076bf653e4de1e99ba6792b4187d5713e9))
- **tui:** Keep the live preview from desyncing by a row in [#2830](https://github.com/agent-of-empires/agent-of-empires/pull/2830) by [@njbrake](https://github.com/njbrake) ([`5826e0f`](https://github.com/agent-of-empires/agent-of-empires/commit/5826e0fd33fbecdf16c54e1f0ee0c67bdbe83397))
- **web:** Present multi-session deletes as workspace actions in [#2827](https://github.com/agent-of-empires/agent-of-empires/pull/2827) by [@Seluj78](https://github.com/Seluj78) ([`9796de0`](https://github.com/agent-of-empires/agent-of-empires/commit/9796de059d125f9c323b7591444956a000d524d0))
- **web:** Preserve right dock tabs on collapse in [#2829](https://github.com/agent-of-empires/agent-of-empires/pull/2829) by [@Seluj78](https://github.com/Seluj78) ([`3f0ee18`](https://github.com/agent-of-empires/agent-of-empires/commit/3f0ee180371796cc47e96ecdd4195fc687f73662))
- **git:** Make cleanup running-state probe warn runtime-neutral in [#2838](https://github.com/agent-of-empires/agent-of-empires/pull/2838) by [@njbrake](https://github.com/njbrake) ([`f937959`](https://github.com/agent-of-empires/agent-of-empires/commit/f937959d45a0fcc069217726fbaa64052429afad))
- **server:** Defer passive-status unread mark until persist Ok in [#2850](https://github.com/agent-of-empires/agent-of-empires/pull/2850) by [@njbrake](https://github.com/njbrake) ([`7f6914d`](https://github.com/agent-of-empires/agent-of-empires/commit/7f6914dee02b6757e265841def8fa985895fe1d0))
- **containers:** Harden RuntimeBase classifier plumbing on edge cases in [#2845](https://github.com/agent-of-empires/agent-of-empires/pull/2845) by [@njbrake](https://github.com/njbrake) ([`02e569b`](https://github.com/agent-of-empires/agent-of-empires/commit/02e569b37edb8917889fb5780f832fcb60d46ea0))
- Disable trust-folder prompt for YOLO-mode sandboxed sessions in [#2840](https://github.com/agent-of-empires/agent-of-empires/pull/2840) by [@njbrake](https://github.com/njbrake) ([`b009fe4`](https://github.com/agent-of-empires/agent-of-empires/commit/b009fe4e4d948b5682ab02bbfbc036b1d4e5628b))
- **tui:** Honor repo config sandbox.default_image in new-session dialog in [#2833](https://github.com/agent-of-empires/agent-of-empires/pull/2833) by [@njbrake](https://github.com/njbrake) ([`76b87ff`](https://github.com/agent-of-empires/agent-of-empires/commit/76b87ffc8f841c2c0b881e11165d381de780b6e3))
- **config:** Read-modify-write config.toml and split app_state into state.toml in [#2821](https://github.com/agent-of-empires/agent-of-empires/pull/2821) by [@athal7](https://github.com/athal7) ([`4a3bdb2`](https://github.com/agent-of-empires/agent-of-empires/commit/4a3bdb2872d77406b4bdace6c0b468fbd7124fc0))
- **config:** Repair rustdoc private intra-doc link on state.toml helper in [#2868](https://github.com/agent-of-empires/agent-of-empires/pull/2868) by [@njbrake](https://github.com/njbrake) ([`e65c03c`](https://github.com/agent-of-empires/agent-of-empires/commit/e65c03cdb44a14be01ae05fc5cd3b7efdbf69384))
- Stop a dead tool-session pane's Ctrl+C from killing aoe itself in [#2839](https://github.com/agent-of-empires/agent-of-empires/pull/2839) by [@athal7](https://github.com/athal7) ([`16a26ae`](https://github.com/agent-of-empires/agent-of-empires/commit/16a26ae8f5c0108b7fe7a31c98899db826680375))
- **tui:** Show Tab as Enter's attach/live-send complement in the footer in [#2862](https://github.com/agent-of-empires/agent-of-empires/pull/2862) by [@hamid-mouti](https://github.com/hamid-mouti) ([`49c9785`](https://github.com/agent-of-empires/agent-of-empires/commit/49c9785551be01f119527c84b6336bda20159890))
- **server:** GC stale ACP reconciler maps on session delete in [#2836](https://github.com/agent-of-empires/agent-of-empires/pull/2836) by [@njbrake](https://github.com/njbrake) ([`a38b51b`](https://github.com/agent-of-empires/agent-of-empires/commit/a38b51b25eacffd02db157437408884f9e073ed1))
- **sandbox:** Send container workdir on session/new for sandboxed agents in [#2873](https://github.com/agent-of-empires/agent-of-empires/pull/2873) by [@Seluj78](https://github.com/Seluj78) ([`1291042`](https://github.com/agent-of-empires/agent-of-empires/commit/1291042dc0f88466b099b1393397c9610e748de1))
- **web:** Cap context menus with dvh so mobile Delete stays reachable in [#2872](https://github.com/agent-of-empires/agent-of-empires/pull/2872) by [@Seluj78](https://github.com/Seluj78) ([`7bee7b7`](https://github.com/agent-of-empires/agent-of-empires/commit/7bee7b7fe313537649e1e839458c1f97c64a7481))
- **profile:** Stop -p/--profile from lazily creating unknown profiles in [#2874](https://github.com/agent-of-empires/agent-of-empires/pull/2874) by [@athal7](https://github.com/athal7) ([`12acd8f`](https://github.com/agent-of-empires/agent-of-empires/commit/12acd8ff6d229a923a5d5632123bd7ba461b7018))
- **test:** Skip chmod write-failure injection when running as root in [#2876](https://github.com/agent-of-empires/agent-of-empires/pull/2876) by [@njbrake](https://github.com/njbrake) ([`9f6fd9d`](https://github.com/agent-of-empires/agent-of-empires/commit/9f6fd9d26059e4ef758be9ee39ed7aaeabe0e984))
- **test:** Scope git file-transport opt-in per-command, drop global env race in [#2877](https://github.com/agent-of-empires/agent-of-empires/pull/2877) by [@njbrake](https://github.com/njbrake) ([`1615964`](https://github.com/agent-of-empires/agent-of-empires/commit/16159646ee580e0e4a5ca3a02eb402689d33b8c0))
- **test:** Isolate HOME in resume_intent_default_uses_observed in [#2879](https://github.com/agent-of-empires/agent-of-empires/pull/2879) by [@njbrake](https://github.com/njbrake) ([`d951f90`](https://github.com/agent-of-empires/agent-of-empires/commit/d951f902f84071ee8bccaccc110627495074d90e))
- **sandbox:** Trust codex and gemini yolo workdirs in [#2855](https://github.com/agent-of-empires/agent-of-empires/pull/2855) by [@Seluj78](https://github.com/Seluj78) ([`de1955b`](https://github.com/agent-of-empires/agent-of-empires/commit/de1955bf5e9e9a20052c6edf146a323ee489910e))
- **web:** Preserve terminal key combos in [#2854](https://github.com/agent-of-empires/agent-of-empires/pull/2854) by [@Seluj78](https://github.com/Seluj78) ([`38f38bd`](https://github.com/agent-of-empires/agent-of-empires/commit/38f38bd777233c8371473141c5b4c38fb97913b8))
- **test:** Give each test process a unique tmux socket and tear e2e servers down in [#2880](https://github.com/agent-of-empires/agent-of-empires/pull/2880) by [@njbrake](https://github.com/njbrake) ([`c64c1b8`](https://github.com/agent-of-empires/agent-of-empires/commit/c64c1b87ec3103a80013f1dbc023700c006d65da))
- **tmux:** Treat "no server running" as empty, not a warn in [#2884](https://github.com/agent-of-empires/agent-of-empires/pull/2884) by [@Seluj78](https://github.com/Seluj78) ([`7ddeebc`](https://github.com/agent-of-empires/agent-of-empires/commit/7ddeebc7c3e052e779f8961ef754caa6af5aac56))
- **tui:** Fall back to send-keys when VT socket write fails in [#2882](https://github.com/agent-of-empires/agent-of-empires/pull/2882) by [@athal7](https://github.com/athal7) ([`8ec0d35`](https://github.com/agent-of-empires/agent-of-empires/commit/8ec0d35cbdab3c05e9959f9db17fb5a885eb373a))
- **tui:** Drop the pin/unpin confirmation popups in [#2890](https://github.com/agent-of-empires/agent-of-empires/pull/2890) by [@njbrake](https://github.com/njbrake) ([`2dcfd94`](https://github.com/agent-of-empires/agent-of-empires/commit/2dcfd943c176d0a59299c7c4488ae02293ca9869))
- **acp:** Skip lifecycle envelopes when no prompt is in flight in [#2891](https://github.com/agent-of-empires/agent-of-empires/pull/2891) by [@Seluj78](https://github.com/Seluj78) ([`af73ab2`](https://github.com/agent-of-empires/agent-of-empires/commit/af73ab2e0851b0cda57cafe328affb7cf864ff63))


### Features

- Add composer action extension point in [#2585](https://github.com/agent-of-empires/agent-of-empires/pull/2585) by [@amanzainal](https://github.com/amanzainal) ([`8f21510`](https://github.com/agent-of-empires/agent-of-empires/commit/8f215108ffe1e57989e53cce671f4c7f7f6512b3))
- **web:** Explain composer usage/cost indicator with a hover tooltip in [#2806](https://github.com/agent-of-empires/agent-of-empires/pull/2806) by [@Seluj78](https://github.com/Seluj78) ([`02350c2`](https://github.com/agent-of-empires/agent-of-empires/commit/02350c242a94d7207486b0f2ab48ea6679833fa9))
- **serve:** Use full first-turn context for smart rename and add opt-in prompt-start timing in [#2811](https://github.com/agent-of-empires/agent-of-empires/pull/2811) by [@Seluj78](https://github.com/Seluj78) ([`49fdc1f`](https://github.com/agent-of-empires/agent-of-empires/commit/49fdc1f7d59657322fa36338ba30cbe651781ab0))
- **tui:** Auto-enter live-send on view switch, support Tool view in [#2777](https://github.com/agent-of-empires/agent-of-empires/pull/2777) by [@athal7](https://github.com/athal7) ([`8fcfd2c`](https://github.com/agent-of-empires/agent-of-empires/commit/8fcfd2c00b5fc8b98d447c6578fbddab257c3f25))
- Respond to agent permission prompts from the sidebar in [#2764](https://github.com/agent-of-empires/agent-of-empires/pull/2764) by [@athal7](https://github.com/athal7) ([`77dc53f`](https://github.com/agent-of-empires/agent-of-empires/commit/77dc53f430fa209de7985a0ec46dc27a352b538b))
- **acp:** Agent-agnostic conversation summary for structured sessions in [#2814](https://github.com/agent-of-empires/agent-of-empires/pull/2814) by [@Seluj78](https://github.com/Seluj78) ([`b243243`](https://github.com/agent-of-empires/agent-of-empires/commit/b243243ad8490fc9671ce4e3e3f46381637168bd))
- Add sandbox.network config for container network isolation in [#2824](https://github.com/agent-of-empires/agent-of-empires/pull/2824) by [@njbrake](https://github.com/njbrake) ([`d9fa418`](https://github.com/agent-of-empires/agent-of-empires/commit/d9fa41886a0ffbc65c48e12591dfe38c960a4035))
- Per-session color labels settable via CLI and web (#2383) in [#2851](https://github.com/agent-of-empires/agent-of-empires/pull/2851) by [@njbrake](https://github.com/njbrake) ([`8d7b312`](https://github.com/agent-of-empires/agent-of-empires/commit/8d7b31222d0d4c5587b5138a0d606d6d3b139ef4))
- Add tmux socket name setting for session isolation in [#2846](https://github.com/agent-of-empires/agent-of-empires/pull/2846) by [@njbrake](https://github.com/njbrake) ([`d7bb5e8`](https://github.com/agent-of-empires/agent-of-empires/commit/d7bb5e8259e54790be66cb6df8ed3aa9a0501965))
- **web:** Add mobile sidebar-side setting (left/right) in [#2844](https://github.com/agent-of-empires/agent-of-empires/pull/2844) by [@njbrake](https://github.com/njbrake) ([`a2a02c1`](https://github.com/agent-of-empires/agent-of-empires/commit/a2a02c1c3377be54711c7932794f3d3d8d48189e))
- **tui:** Run background tool commands in [#2856](https://github.com/agent-of-empires/agent-of-empires/pull/2856) by [@Seluj78](https://github.com/Seluj78) ([`a8aa025`](https://github.com/agent-of-empires/agent-of-empires/commit/a8aa025a59ca58a3b1b82941201068949722233c))
- **serve:** Add Host/Origin DNS-rebinding gate; --behind-proxy and hostname access to 0.0.0.0 now need --allowed-host in [#2835](https://github.com/agent-of-empires/agent-of-empires/pull/2835) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e9a0f23`](https://github.com/agent-of-empires/agent-of-empires/commit/e9a0f23b2beff265cbb36ca28f3fa0605e078aa5))


### Other

- Remove support for x86_64-darwin in [#2778](https://github.com/agent-of-empires/agent-of-empires/pull/2778) by [@neunenak](https://github.com/neunenak) ([`fed711b`](https://github.com/agent-of-empires/agent-of-empires/commit/fed711b4da6a900dab3df71e9c3b385a9f432f3f))


### Performance

- **tui:** Cut live-mode input and echo latency to near-attach in [#2822](https://github.com/agent-of-empires/agent-of-empires/pull/2822) by [@njbrake](https://github.com/njbrake) ([`7f46fcf`](https://github.com/agent-of-empires/agent-of-empires/commit/7f46fcf884206057816b1ad84a3fc5f9a3d8fdcd))



### New Contributors

- [@athal7](https://github.com/athal7) made their first contribution in [#2882](https://github.com/agent-of-empires/agent-of-empires/pull/2882)
- [@hamid-mouti](https://github.com/hamid-mouti) made their first contribution in [#2862](https://github.com/agent-of-empires/agent-of-empires/pull/2862)
- [@guozi-lab](https://github.com/guozi-lab) made their first contribution in [#2779](https://github.com/agent-of-empires/agent-of-empires/pull/2779)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.12.1...v1.13.0
## [1.12.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.12.1) - 2026-07-08



### Bug Fixes

- Stop orphaning sandbox containers on session delete and create in [#2576](https://github.com/agent-of-empires/agent-of-empires/pull/2576) by [@peteski22](https://github.com/peteski22) ([`785547f`](https://github.com/agent-of-empires/agent-of-empires/commit/785547f813226a4d4905f316b6b6bad9c4d1a805))
- **session:** Honor repo-local overrides in smart-rename indicator + gate (closes #2351) in [#2602](https://github.com/agent-of-empires/agent-of-empires/pull/2602) by [@jerome-benoit](https://github.com/jerome-benoit) ([`4654abf`](https://github.com/agent-of-empires/agent-of-empires/commit/4654abf85a599c670f852968f825c58f3d8d371e))
- **tui:** Sort storages.keys() before feeding rewire helpers (closes #2584) in [#2604](https://github.com/agent-of-empires/agent-of-empires/pull/2604) by [@jerome-benoit](https://github.com/jerome-benoit) ([`eeda766`](https://github.com/agent-of-empires/agent-of-empires/commit/eeda7665c638bb50040db472aa4bdab19a8c532e))
- **serve:** Honor loopback trust in handler-side elevation gates in [#2611](https://github.com/agent-of-empires/agent-of-empires/pull/2611) by [@Seluj78](https://github.com/Seluj78) ([`7812fd1`](https://github.com/agent-of-empires/agent-of-empires/commit/7812fd170c6cbd8f91f6d0e7e83d16ceef83a8b5))
- **tmux:** Fix poisoned paired-terminal shell and isolate the dev tmux socket in [#2617](https://github.com/agent-of-empires/agent-of-empires/pull/2617) by [@Seluj78](https://github.com/Seluj78) ([`c6143db`](https://github.com/agent-of-empires/agent-of-empires/commit/c6143dbf20b58ff108c3fdd02ceeb1a298df11c8))
- **acp:** Recover runner PID via SO_PEERCRED when registry unreadable (closes #2102) in [#2618](https://github.com/agent-of-empires/agent-of-empires/pull/2618) by [@jerome-benoit](https://github.com/jerome-benoit) ([`de18775`](https://github.com/agent-of-empires/agent-of-empires/commit/de1877536cb87ad31bb7d5df79d44f74a2666f39))
- **server:** Stop rejecting session title/group on shell metacharacters in [#2626](https://github.com/agent-of-empires/agent-of-empires/pull/2626) by [@Seluj78](https://github.com/Seluj78) ([`1adbfe7`](https://github.com/agent-of-empires/agent-of-empires/commit/1adbfe7552708b606790f4dffab1987e8681dede))
- **acp:** Seed sidebar status from post-Stopped agent activity in [#2627](https://github.com/agent-of-empires/agent-of-empires/pull/2627) by [@Seluj78](https://github.com/Seluj78) ([`1d01b51`](https://github.com/agent-of-empires/agent-of-empires/commit/1d01b518de654060f1532d4616be80a2fa34faee))
- **tui:** Remove doubled border seam in stacked mode (closes #2301) in [#2622](https://github.com/agent-of-empires/agent-of-empires/pull/2622) by [@jerome-benoit](https://github.com/jerome-benoit) ([`483bc2e`](https://github.com/agent-of-empires/agent-of-empires/commit/483bc2e891e806c50086272d5a449dd7d2c76796))
- **cockpit:** Sessions stuck 'running' around async background agents and mid-stream stalls in [#2629](https://github.com/agent-of-empires/agent-of-empires/pull/2629) by [@Seluj78](https://github.com/Seluj78) ([`af42727`](https://github.com/agent-of-empires/agent-of-empires/commit/af427278914a4e9e2ffd4bda8a8dd9548a105356))
- Remove Blacksmith CI runner fallback vars in [#2638](https://github.com/agent-of-empires/agent-of-empires/pull/2638) by [@Seluj78](https://github.com/Seluj78) ([`000c174`](https://github.com/agent-of-empires/agent-of-empires/commit/000c1740fa7230d8e1aa226b057581b5d3acde49))
- **acp:** Peer_pid_from_socket bounds connect() with non-blocking + poll(POLLOUT, 100ms) (closes #2621) in [#2630](https://github.com/agent-of-empires/agent-of-empires/pull/2630) by [@jerome-benoit](https://github.com/jerome-benoit) ([`da03c5f`](https://github.com/agent-of-empires/agent-of-empires/commit/da03c5ff2c8fafe7fb5d23907829d73e16d041bc))
- **serve:** Skip .git probe for protected $HOME folders to avoid macOS TCC prompts in [#2644](https://github.com/agent-of-empires/agent-of-empires/pull/2644) by [@Seluj78](https://github.com/Seluj78) ([`1636974`](https://github.com/agent-of-empires/agent-of-empires/commit/16369747a0a3e89b655c074a1953546467131d6a))
- **plugin:** Peel annotated tags in ls_remote to stop phantom update loop in [#2648](https://github.com/agent-of-empires/agent-of-empires/pull/2648) by [@Seluj78](https://github.com/Seluj78) ([`b474a5b`](https://github.com/agent-of-empires/agent-of-empires/commit/b474a5b56ca7107f12ebb817d3338501904e1291))
- **acp:** Recover a bg-Bash turn stalled mid-stream in ~2 min, not 30 in [#2649](https://github.com/agent-of-empires/agent-of-empires/pull/2649) by [@Seluj78](https://github.com/Seluj78) ([`2c5a9fe`](https://github.com/agent-of-empires/agent-of-empires/commit/2c5a9fef3c206bed188467483c9378c0e870f19a))
- **session:** Preserve sandboxed opencode.db across launches; only skip_entries needed for host-drift protection (closes #2605) in [#2650](https://github.com/agent-of-empires/agent-of-empires/pull/2650) by [@jerome-benoit](https://github.com/jerome-benoit) ([`c3b19f9`](https://github.com/agent-of-empires/agent-of-empires/commit/c3b19f993c095ef197f3ac8c6456355ca7897f00))
- **session:** Defer smart-rename to turn-complete + bound global concurrency (closes #2348) in [#2651](https://github.com/agent-of-empires/agent-of-empires/pull/2651) by [@jerome-benoit](https://github.com/jerome-benoit) ([`165f793`](https://github.com/agent-of-empires/agent-of-empires/commit/165f79326a46b1fa0742eb5094f008084bda1fbf))
- **containers:** Close the swallowing-existence-probe bug class in [#2652](https://github.com/agent-of-empires/agent-of-empires/pull/2652) by [@jerome-benoit](https://github.com/jerome-benoit) ([`83d110c`](https://github.com/agent-of-empires/agent-of-empires/commit/83d110c5b7efabcb5d76c034f232941bc95b6bb1))
- **containers:** Per-runtime permission_denied_markers in [#2664](https://github.com/agent-of-empires/agent-of-empires/pull/2664) by [@jerome-benoit](https://github.com/jerome-benoit) ([`cc7947e`](https://github.com/agent-of-empires/agent-of-empires/commit/cc7947ecaade0c6081158e5e210ce0de5ec23587))
- **web:** Compute live-terminal cursor column by cell width, not code units in [#2675](https://github.com/agent-of-empires/agent-of-empires/pull/2675) by [@Seluj78](https://github.com/Seluj78) ([`59651b5`](https://github.com/agent-of-empires/agent-of-empires/commit/59651b58a5d1637cd9f89e10a42706100309eb0d))
- **web:** Restore clipboard image paste in the live terminal in [#2682](https://github.com/agent-of-empires/agent-of-empires/pull/2682) by [@Seluj78](https://github.com/Seluj78) ([`d917362`](https://github.com/agent-of-empires/agent-of-empires/commit/d91736226e0fd80e61d71be44d86b51b6cc3dcd8))
- **web:** Disable worktree toggle for non-git folders, surface a typed create error in [#2683](https://github.com/agent-of-empires/agent-of-empires/pull/2683) by [@Seluj78](https://github.com/Seluj78) ([`b6168bc`](https://github.com/agent-of-empires/agent-of-empires/commit/b6168bca5c1c1d990ea9d5eb15ee8a57ed06b20f))
- **web:** Fill and blink the live terminal cursor while focused in [#2687](https://github.com/agent-of-empires/agent-of-empires/pull/2687) by [@Seluj78](https://github.com/Seluj78) ([`cdf29ac`](https://github.com/agent-of-empires/agent-of-empires/commit/cdf29ac9e44170d6adaf6b8fd7f2bbf01a2c34a6))
- **acp:** Forward SSH_AUTH_SOCK to spawned agents for git-over-SSH in [#2692](https://github.com/agent-of-empires/agent-of-empires/pull/2692) by [@Seluj78](https://github.com/Seluj78) ([`daf3cf8`](https://github.com/agent-of-empires/agent-of-empires/commit/daf3cf895907172a709b595087bbfb0acfbede94))
- **session:** Activity age resets to <1m on TUI/daemon reload in [#2697](https://github.com/agent-of-empires/agent-of-empires/pull/2697) by [@Seluj78](https://github.com/Seluj78) ([`6b66437`](https://github.com/agent-of-empires/agent-of-empires/commit/6b664379dae2298a5f8c4e73286438670d132f56))
- **git:** Promote branch_exists to fail-closed tri-state (closes #2653) in [#2689](https://github.com/agent-of-empires/agent-of-empires/pull/2689) by [@jerome-benoit](https://github.com/jerome-benoit) ([`069e751`](https://github.com/agent-of-empires/agent-of-empires/commit/069e751506546818c4f5abac50638387639f3c51))
- **web:** Image paste, Alt-key forwarding, and live-ws proxy in [#2637](https://github.com/agent-of-empires/agent-of-empires/pull/2637) by [@SYU8384](https://github.com/SYU8384) ([`c3da21e`](https://github.com/agent-of-empires/agent-of-empires/commit/c3da21ea1a83346e07315bfa95d2f86bce43fb58))
- **session:** Sanitize invalid branch ref edges in [#2702](https://github.com/agent-of-empires/agent-of-empires/pull/2702) by [@fengjikui](https://github.com/fengjikui) ([`c737244`](https://github.com/agent-of-empires/agent-of-empires/commit/c73724431505017351a0f24d4067d210803c9dc0))
- Validate plugin uninstall targets in [#2701](https://github.com/agent-of-empires/agent-of-empires/pull/2701) by [@fengjikui](https://github.com/fengjikui) ([`7c27dad`](https://github.com/agent-of-empires/agent-of-empires/commit/7c27dad9d9edb66225f12f8ff65d47ccd043fe9f))
- Preserve structured sessions across state rewrites in [#2639](https://github.com/agent-of-empires/agent-of-empires/pull/2639) by [@SYU8384](https://github.com/SYU8384) ([`d561a96`](https://github.com/agent-of-empires/agent-of-empires/commit/d561a96e13af5e9a0258ccd466aeb2dc4ce8c286))
- **tui:** Keep search matches on Enter so n/N can cycle (closes #2676) in [#2688](https://github.com/agent-of-empires/agent-of-empires/pull/2688) by [@jerome-benoit](https://github.com/jerome-benoit) ([`bfd1c06`](https://github.com/agent-of-empires/agent-of-empires/commit/bfd1c06b9e41f311928a4c1b8464cdaf7f68278c))
- **cli:** Sanitize explicit worktree branches in [#2698](https://github.com/agent-of-empires/agent-of-empires/pull/2698) by [@fengjikui](https://github.com/fengjikui) ([`5933773`](https://github.com/agent-of-empires/agent-of-empires/commit/5933773439e1514df48063682d36bed1f926a12d))
- **session:** Guard the drain against same-cwd session-id clobbering in [#2709](https://github.com/agent-of-empires/agent-of-empires/pull/2709) by [@Seluj78](https://github.com/Seluj78) ([`4e4190c`](https://github.com/agent-of-empires/agent-of-empires/commit/4e4190c956f7606d0fa7cfad8931895a9533e451))
- **web:** Dedupe tool_start across the history page seam on prepend in [#2712](https://github.com/agent-of-empires/agent-of-empires/pull/2712) by [@Seluj78](https://github.com/Seluj78) ([`f54f543`](https://github.com/agent-of-empires/agent-of-empires/commit/f54f543c769226a93858e4c974c832825c283121))
- **tui:** Keep Trash collapsed on delete and skip trash in w-navigation in [#2710](https://github.com/agent-of-empires/agent-of-empires/pull/2710) by [@Eric162](https://github.com/Eric162) ([`434e18b`](https://github.com/agent-of-empires/agent-of-empires/commit/434e18b00f225e46a3f02380c2592e7bcf23cee2))
- **tui:** Exclude trashed sessions from sidebar group count in [#2732](https://github.com/agent-of-empires/agent-of-empires/pull/2732) by [@MatthewWolff](https://github.com/MatthewWolff) ([`d4fb61f`](https://github.com/agent-of-empires/agent-of-empires/commit/d4fb61f7d34293e28eb1fb9bb7c0c0cad7421b1c))
- **tui:** Open project add form from empty picker in [#2738](https://github.com/agent-of-empires/agent-of-empires/pull/2738) by [@Seluj78](https://github.com/Seluj78) ([`98507b7`](https://github.com/agent-of-empires/agent-of-empires/commit/98507b713696026ca1845c25940784c9c62bb52f))
- **tui:** Reveal hidden idle sessions on w in [#2740](https://github.com/agent-of-empires/agent-of-empires/pull/2740) by [@Seluj78](https://github.com/Seluj78) ([`fe5b72f`](https://github.com/agent-of-empires/agent-of-empires/commit/fe5b72fca268680d1dc5f7d1fc41b5596f8d8393))


### Features

- Fork a session to branch convo into new session in [#2569](https://github.com/agent-of-empires/agent-of-empires/pull/2569) by [@MatthewWolff](https://github.com/MatthewWolff) ([`e948735`](https://github.com/agent-of-empires/agent-of-empires/commit/e9487358b0a0700743796aa14874cd058a8317ee))
- **session:** Add auto-resume toggle and fix resume-probe retry loop in [#2612](https://github.com/agent-of-empires/agent-of-empires/pull/2612) by [@Seluj78](https://github.com/Seluj78) ([`fefe603`](https://github.com/agent-of-empires/agent-of-empires/commit/fefe6039941ad15b9e0dfd58aa52fd26c6c82460))
- **session:** Add GitHub Copilot CLI session resume in [#2521](https://github.com/agent-of-empires/agent-of-empires/pull/2521) by [@anxkhn](https://github.com/anxkhn) ([`2c40a97`](https://github.com/agent-of-empires/agent-of-empires/commit/2c40a97d562e32125abd06e5cb7abf8c31083936))
- **web:** Remember last agent instruction in session wizard in [#2620](https://github.com/agent-of-empires/agent-of-empires/pull/2620) by [@Seluj78](https://github.com/Seluj78) ([`6b45f1c`](https://github.com/agent-of-empires/agent-of-empires/commit/6b45f1cb1f37399a8f41e0daedd05a3d53b8197d))
- **web:** Let users pick the terminal font family in [#2619](https://github.com/agent-of-empires/agent-of-empires/pull/2619) by [@Seluj78](https://github.com/Seluj78) ([`809e4c1`](https://github.com/agent-of-empires/agent-of-empires/commit/809e4c1928254e3b940df9e93ce94b90ede63daf))
- Extend first-run tour to open Settings for worktree and plugins in [#2634](https://github.com/agent-of-empires/agent-of-empires/pull/2634) by [@Seluj78](https://github.com/Seluj78) ([`05269e9`](https://github.com/agent-of-empires/agent-of-empires/commit/05269e91aa13fbf5b1af8505b8f54d87f9fdd981))
- **plugin:** Add manifest identity icons (icon, icon_asset) and a discovery source avatar in [#2636](https://github.com/agent-of-empires/agent-of-empires/pull/2636) by [@Seluj78](https://github.com/Seluj78) ([`9747785`](https://github.com/agent-of-empires/agent-of-empires/commit/9747785a9094aad70cba6d582a04aa8f001191f2))
- **acp:** Per-agent structured-view defaults editor (model, mode, per-model thinking) in [#2635](https://github.com/agent-of-empires/agent-of-empires/pull/2635) by [@Seluj78](https://github.com/Seluj78) ([`1b0c32a`](https://github.com/agent-of-empires/agent-of-empires/commit/1b0c32a3aa797c6b7fe636c4e5895da2b95432ea))
- **web:** Render a plugin's icon_asset in the activity bar and dock tab in [#2647](https://github.com/agent-of-empires/agent-of-empires/pull/2647) by [@Seluj78](https://github.com/Seluj78) ([`3283a0a`](https://github.com/agent-of-empires/agent-of-empires/commit/3283a0aba1e0b281f5fe2e41ea939a6bbb172794))
- **cli:** Add `aoe session import` to bulk-import Claude Code sessions in [#2661](https://github.com/agent-of-empires/agent-of-empires/pull/2661) by [@Seluj78](https://github.com/Seluj78) ([`64d88d0`](https://github.com/agent-of-empires/agent-of-empires/commit/64d88d0556ffa01503ac16b331782185b1c2be52))
- **web:** Add "Use this folder" to the directory browser in [#2681](https://github.com/agent-of-empires/agent-of-empires/pull/2681) by [@Seluj78](https://github.com/Seluj78) ([`7dc33f6`](https://github.com/agent-of-empires/agent-of-empires/commit/7dc33f6a9b29978d7897ddc1e838b9c30810b47c))
- **web:** Make agent-output URLs clickable in the terminal view in [#2686](https://github.com/agent-of-empires/agent-of-empires/pull/2686) by [@Seluj78](https://github.com/Seluj78) ([`02fd590`](https://github.com/agent-of-empires/agent-of-empires/commit/02fd5901b13d2e659fb8f6b007563b9e8e86dd39))
- **plugin:** Filter sessions.list and bound UI-state quota per session in [#2695](https://github.com/agent-of-empires/agent-of-empires/pull/2695) by [@Seluj78](https://github.com/Seluj78) ([`1bf90c1`](https://github.com/agent-of-empires/agent-of-empires/commit/1bf90c19de178d400a6d0cf874c35b429c550554))
- **acp:** Raise default structured-view worker cap to 100 in [#2703](https://github.com/agent-of-empires/agent-of-empires/pull/2703) by [@Seluj78](https://github.com/Seluj78) ([`bad349e`](https://github.com/agent-of-empires/agent-of-empires/commit/bad349eaed003cbcf35fc0eca2f11c4e4fa8629b))
- **web:** Support title-derived worktree sessions in [#2737](https://github.com/agent-of-empires/agent-of-empires/pull/2737) by [@Seluj78](https://github.com/Seluj78) ([`d2120b9`](https://github.com/agent-of-empires/agent-of-empires/commit/d2120b93ee911c85dd967974ac923bc5c90f8420))
- **agents:** Configure hook status maps in [#2736](https://github.com/agent-of-empires/agent-of-empires/pull/2736) by [@Seluj78](https://github.com/Seluj78) ([`e6f2465`](https://github.com/agent-of-empires/agent-of-empires/commit/e6f24656aa820bd664c3e517c6d99c7bb9f0c8d1))
- **ui:** Make session row suffix configurable in [#2713](https://github.com/agent-of-empires/agent-of-empires/pull/2713) by [@Seluj78](https://github.com/Seluj78) ([`61a6fd0`](https://github.com/agent-of-empires/agent-of-empires/commit/61a6fd09dee88fe6169d84f91fc0e4714d03c02c))


### Performance

- **acp:** Index event-store lookups by discriminant to fix /api/sessions scans in [#2623](https://github.com/agent-of-empires/agent-of-empires/pull/2623) by [@gilbertl](https://github.com/gilbertl) ([`a20f636`](https://github.com/agent-of-empires/agent-of-empires/commit/a20f636208d5ac37422d86b5e91d6180105566a6))
- **session:** Fast-path smart-rename listener gate on Event variant in [#2662](https://github.com/agent-of-empires/agent-of-empires/pull/2662) by [@jerome-benoit](https://github.com/jerome-benoit) ([`f633feb`](https://github.com/agent-of-empires/agent-of-empires/commit/f633feba758c618b50bc884c7e2f2c476cdab3ee))



### New Contributors

- [@fengjikui](https://github.com/fengjikui) made their first contribution in [#2698](https://github.com/agent-of-empires/agent-of-empires/pull/2698)
- [@SYU8384](https://github.com/SYU8384) made their first contribution in [#2639](https://github.com/agent-of-empires/agent-of-empires/pull/2639)
- [@anxkhn](https://github.com/anxkhn) made their first contribution in [#2521](https://github.com/agent-of-empires/agent-of-empires/pull/2521)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.12.0...v1.12.1
## [1.12.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.12.0) - 2026-07-01



### Bug Fixes

- **worktree:** Dedupe generated civ branches in [#2441](https://github.com/agent-of-empires/agent-of-empires/pull/2441) by [@Seluj78](https://github.com/Seluj78) ([`75cee7b`](https://github.com/agent-of-empires/agent-of-empires/commit/75cee7bac9f5580907c990b3c8f335d17a30ab84))
- **acp:** Enrich opencode approval context in [#2450](https://github.com/agent-of-empires/agent-of-empires/pull/2450) by [@Seluj78](https://github.com/Seluj78) ([`b5dc10f`](https://github.com/agent-of-empires/agent-of-empires/commit/b5dc10f658d53807944c8d3edca0610915af2ea0))
- **serve:** Drop passphrase elevation for plugin pane actions in [#2456](https://github.com/agent-of-empires/agent-of-empires/pull/2456) by [@Seluj78](https://github.com/Seluj78) ([`1780a6c`](https://github.com/agent-of-empires/agent-of-empires/commit/1780a6c7ee04d4b5a9e0a621d622a1d27ad457bc))
- **acp:** Ignore claude acp title pushes in [#2457](https://github.com/agent-of-empires/agent-of-empires/pull/2457) by [@Seluj78](https://github.com/Seluj78) ([`e86947a`](https://github.com/agent-of-empires/agent-of-empires/commit/e86947a8c1b2224fa167f68f4bdc68cd34f6964e))
- **acp:** Stdin keepalive to unstick a stalled agent mid-turn in [#2459](https://github.com/agent-of-empires/agent-of-empires/pull/2459) by [@Seluj78](https://github.com/Seluj78) ([`b89dd5d`](https://github.com/agent-of-empires/agent-of-empires/commit/b89dd5d559f28182ebf80a9b109d2491de5c18f5))
- **hooks:** Gate macos-only TempDir import in [#2478](https://github.com/agent-of-empires/agent-of-empires/pull/2478) by [@Seluj78](https://github.com/Seluj78) ([`ffe7ac3`](https://github.com/agent-of-empires/agent-of-empires/commit/ffe7ac363f28394fc3c1befeaf2341bffb8da02b))
- **session:** Skip corrupt group rows on load in [#2453](https://github.com/agent-of-empires/agent-of-empires/pull/2453) by [@jerome-benoit](https://github.com/jerome-benoit) ([`0f25331`](https://github.com/agent-of-empires/agent-of-empires/commit/0f25331a25759eda1869803ca55c05685f86f3ee))
- **plugins:** Feature plugin-github 1.2.0, unpin broken 1.1.0 in [#2482](https://github.com/agent-of-empires/agent-of-empires/pull/2482) by [@Seluj78](https://github.com/Seluj78) ([`82a70ed`](https://github.com/agent-of-empires/agent-of-empires/commit/82a70ed7d1f4cee1ea8281dcd31357086d8fb00b))
- **notifications:** Retract handled approval/question pushes on other devices in [#2498](https://github.com/agent-of-empires/agent-of-empires/pull/2498) by [@Seluj78](https://github.com/Seluj78) ([`52bd94b`](https://github.com/agent-of-empires/agent-of-empires/commit/52bd94bfe8fe4a911a9e96d6b72d23852a57d923))
- **web:** Persist staged composer attachments in per-session drafts in [#2500](https://github.com/agent-of-empires/agent-of-empires/pull/2500) by [@Seluj78](https://github.com/Seluj78) ([`95aa315`](https://github.com/agent-of-empires/agent-of-empires/commit/95aa3154ae49e78e164d4cc5b1266135a05bbcb4))
- **tui:** Persist trash before tmux teardown in [#2520](https://github.com/agent-of-empires/agent-of-empires/pull/2520) by [@jerome-benoit](https://github.com/jerome-benoit) ([`aa34e44`](https://github.com/agent-of-empires/agent-of-empires/commit/aa34e44574b06136ac3a3525e8e00f617ac65f7a))
- **session:** Exclude stopped peer sids from Claude resume mtime fallback in [#2481](https://github.com/agent-of-empires/agent-of-empires/pull/2481) by [@jerome-benoit](https://github.com/jerome-benoit) ([`283af66`](https://github.com/agent-of-empires/agent-of-empires/commit/283af665eb3f99c09ae80d452e74549d65d259c0))
- **plugins:** Hold the GitHub refresh spinner until the worker's state lands in [#2519](https://github.com/agent-of-empires/agent-of-empires/pull/2519) by [@Seluj78](https://github.com/Seluj78) ([`5c578ba`](https://github.com/agent-of-empires/agent-of-empires/commit/5c578baacdbc9447fd28b649958e5ea49819751d))
- **cli:** Correct trash and purge path bugs (#2524, #2525, #2527, #2534) in [#2542](https://github.com/agent-of-empires/agent-of-empires/pull/2542) by [@Seluj78](https://github.com/Seluj78) ([`560be7a`](https://github.com/agent-of-empires/agent-of-empires/commit/560be7aeff3115c9c8b5467e622dbcdf32ebdeda))
- **serve:** Correct trash/purge server-side defaults (#2523, #2532) in [#2543](https://github.com/agent-of-empires/agent-of-empires/pull/2543) by [@Seluj78](https://github.com/Seluj78) ([`6ef533e`](https://github.com/agent-of-empires/agent-of-empires/commit/6ef533ee85c46aa1cf45773f589e369ee809c18b))
- **web:** Scope Trash to whole workspaces and gate the trashed composer in [#2539](https://github.com/agent-of-empires/agent-of-empires/pull/2539) by [@Seluj78](https://github.com/Seluj78) ([`bfbd508`](https://github.com/agent-of-empires/agent-of-empires/commit/bfbd5082df63b35e37bc1d823d9bdb2c6cad8953))
- Clear idle dormant marker on unarchive in [#2554](https://github.com/agent-of-empires/agent-of-empires/pull/2554) by [@gilbertl](https://github.com/gilbertl) ([`faa7d8c`](https://github.com/agent-of-empires/agent-of-empires/commit/faa7d8cb83e32beb1b9dac9a8a603da995486ad7))
- Update Codex ACP package scope in [#2555](https://github.com/agent-of-empires/agent-of-empires/pull/2555) by [@gilbertl](https://github.com/gilbertl) ([`ac975ac`](https://github.com/agent-of-empires/agent-of-empires/commit/ac975ac187bcfbb5be1b99228304bdebcdac9792))
- **web:** Send backtab (CSI Z) for Shift+Tab in the live terminal in [#2556](https://github.com/agent-of-empires/agent-of-empires/pull/2556) by [@CoreInfusion](https://github.com/CoreInfusion) ([`560af60`](https://github.com/agent-of-empires/agent-of-empires/commit/560af60f6e06b60fb53773005e5adb1c9bf28303))
- **web:** Contain long Trash session names in [#2562](https://github.com/agent-of-empires/agent-of-empires/pull/2562) by [@Seluj78](https://github.com/Seluj78) ([`937acab`](https://github.com/agent-of-empires/agent-of-empires/commit/937acabc574bf6b1d0eac8cb043a77e74fc11598))
- Update Codex ACP yolo mode id in [#2564](https://github.com/agent-of-empires/agent-of-empires/pull/2564) by [@gilbertl](https://github.com/gilbertl) ([`f4b5140`](https://github.com/agent-of-empires/agent-of-empires/commit/f4b514064cf90ebc5d7f3d3f8c6627750bcfcf57))
- **hooks:** Extract Claude session_id via jq in sandbox (closes #1760) in [#2545](https://github.com/agent-of-empires/agent-of-empires/pull/2545) by [@jerome-benoit](https://github.com/jerome-benoit) ([`c4810a5`](https://github.com/agent-of-empires/agent-of-empires/commit/c4810a5a9828e46aa43f0d53fee0f6073bd6eef8))
- **web:** Place sidebar Trash count badge next to the Trash icon in [#2577](https://github.com/agent-of-empires/agent-of-empires/pull/2577) by [@Seluj78](https://github.com/Seluj78) ([`5e4f6cd`](https://github.com/agent-of-empires/agent-of-empires/commit/5e4f6cd60514a87fa1c72b973364f54af91546c5))
- **sidebar:** Suppress unread indicator on archived and snoozed rows in [#2575](https://github.com/agent-of-empires/agent-of-empires/pull/2575) by [@Seluj78](https://github.com/Seluj78) ([`d7be8d9`](https://github.com/agent-of-empires/agent-of-empires/commit/d7be8d9de43271455349d888332944e763fb674a))
- **tui:** Enable kitty keyboard protocol so Shift+Enter inserts a newline in live mode (closes #2362) in [#2582](https://github.com/agent-of-empires/agent-of-empires/pull/2582) by [@jerome-benoit](https://github.com/jerome-benoit) ([`bf7cc36`](https://github.com/agent-of-empires/agent-of-empires/commit/bf7cc3681834ee13e83bb632c9eefe03feadec53))
- **tui:** Persist Reload Failed dialog ack across identical rewire failures (closes #2112) in [#2578](https://github.com/agent-of-empires/agent-of-empires/pull/2578) by [@jerome-benoit](https://github.com/jerome-benoit) ([`92ceeab`](https://github.com/agent-of-empires/agent-of-empires/commit/92ceeab22f7fb61398de69fcc4b24381a840b523))
- **tmux:** Pin pane-base-index 0 in raw new-session tests (#2231) in [#2568](https://github.com/agent-of-empires/agent-of-empires/pull/2568) by [@jerome-benoit](https://github.com/jerome-benoit) ([`51ffaed`](https://github.com/agent-of-empires/agent-of-empires/commit/51ffaed9b846c74c0a8185b2bb2aad10dd20d22f))
- Suppress PWA lifecycle network toasts in [#2588](https://github.com/agent-of-empires/agent-of-empires/pull/2588) by [@amanzainal](https://github.com/amanzainal) ([`583a05b`](https://github.com/agent-of-empires/agent-of-empires/commit/583a05bf7fcd7638e0d65a71918b739dace8abbe))
- **web:** Order Trash section newest-first in [#2599](https://github.com/agent-of-empires/agent-of-empires/pull/2599) by [@Seluj78](https://github.com/Seluj78) ([`dc22d76`](https://github.com/agent-of-empires/agent-of-empires/commit/dc22d764ad66ff19fed5978b5da0346956266bf5))


### Features

- **server:** Render the web live view from the shared VtChannel (event-driven, mouse forwarding) in [#2435](https://github.com/agent-of-empires/agent-of-empires/pull/2435) by [@njbrake](https://github.com/njbrake) ([`13d0752`](https://github.com/agent-of-empires/agent-of-empires/commit/13d0752e4092cca0736793aa9e438b6e2b8333d5))
- **panes:** Tabbed pane groups with multiple terminal tabs in [#2446](https://github.com/agent-of-empires/agent-of-empires/pull/2446) by [@Seluj78](https://github.com/Seluj78) ([`c46b5ed`](https://github.com/agent-of-empires/agent-of-empires/commit/c46b5edb1810df635c87ce660e9a4f81775287ed))
- **web:** Drag-and-drop pane reordering and cross-dock move in [#2458](https://github.com/agent-of-empires/agent-of-empires/pull/2458) by [@Seluj78](https://github.com/Seluj78) ([`093038d`](https://github.com/agent-of-empires/agent-of-empires/commit/093038d947ba1b746e14526e764d527b5829c32a))
- **acp:** Live background sub-agents panel for the async Task tool in [#2461](https://github.com/agent-of-empires/agent-of-empires/pull/2461) by [@Seluj78](https://github.com/Seluj78) ([`0e81d22`](https://github.com/agent-of-empires/agent-of-empires/commit/0e81d22dd02d5caa8161205e585e7e5a2e38abf8))
- **acp:** Resume rate-limited structured sessions in [#2465](https://github.com/agent-of-empires/agent-of-empires/pull/2465) by [@Seluj78](https://github.com/Seluj78) ([`26085ba`](https://github.com/agent-of-empires/agent-of-empires/commit/26085ba6dd04afbe4cd266bd9661b3b2f418df3a))
- **tui:** Render plugin UI slots in the structured view in [#2447](https://github.com/agent-of-empires/agent-of-empires/pull/2447) by [@Seluj78](https://github.com/Seluj78) ([`d8a2b21`](https://github.com/agent-of-empires/agent-of-empires/commit/d8a2b2164a76b891f9f7e1c5be43440c190bc2b3))
- **plugin-ui:** Render a PR comment block and validated hex color in plugin panes in [#2442](https://github.com/agent-of-empires/agent-of-empires/pull/2442) by [@Seluj78](https://github.com/Seluj78) ([`2ffd4c8`](https://github.com/agent-of-empires/agent-of-empires/commit/2ffd4c8765afcb1efb064dfc4fb8e1f3f5230a71))
- **plugins:** Add status manifest section and aoe_version host compatibility in [#2469](https://github.com/agent-of-empires/agent-of-empires/pull/2469) by [@Seluj78](https://github.com/Seluj78) ([`893b493`](https://github.com/agent-of-empires/agent-of-empires/commit/893b4939e1b1836b09a16ed506f3672d0f6d1ecb))
- **telemetry:** Add plugin-adoption census to usage_snapshot in [#2471](https://github.com/agent-of-empires/agent-of-empires/pull/2471) by [@Seluj78](https://github.com/Seluj78) ([`ed4ccc3`](https://github.com/agent-of-empires/agent-of-empires/commit/ed4ccc37a7fe49fd75e27877d9d321265c495213))
- **web:** Render plugin sort-key and filter-facet slots in the dashboard sidebar in [#2470](https://github.com/agent-of-empires/agent-of-empires/pull/2470) by [@Seluj78](https://github.com/Seluj78) ([`51e4ba2`](https://github.com/agent-of-empires/agent-of-empires/commit/51e4ba24a0113f46d8147939c6d2e0530c6c9f93))
- **plugin:** Pane 64KB payload budget and expandable comment bodies in [#2476](https://github.com/agent-of-empires/agent-of-empires/pull/2476) by [@Seluj78](https://github.com/Seluj78) ([`4bcfee7`](https://github.com/agent-of-empires/agent-of-empires/commit/4bcfee767e9b44b5e3a43d4e4553ac93bad0cdce))
- **plugins:** Add GitHub discovery and update checks (#2365) in [#2473](https://github.com/agent-of-empires/agent-of-empires/pull/2473) by [@Seluj78](https://github.com/Seluj78) ([`c392152`](https://github.com/agent-of-empires/agent-of-empires/commit/c392152a63ffbb91e9e4700fde1220e3eea58eb2))
- **plugin:** Per-version featured verification and load-path hash memo in [#2472](https://github.com/agent-of-empires/agent-of-empires/pull/2472) by [@Seluj78](https://github.com/Seluj78) ([`eed4307`](https://github.com/agent-of-empires/agent-of-empires/commit/eed4307c18952e62d04b03c829a1a1691b30fb87))
- **plugin:** Feature plugin-github 1.0.0 and 1.1.0 releases in [#2479](https://github.com/agent-of-empires/agent-of-empires/pull/2479) by [@Seluj78](https://github.com/Seluj78) ([`d38bf11`](https://github.com/agent-of-empires/agent-of-empires/commit/d38bf11f17b7f040d9e6d5fcfee244d88b7fe713))
- **plugin:** Default install to latest release and fix featured build-tree load in [#2480](https://github.com/agent-of-empires/agent-of-empires/pull/2480) by [@Seluj78](https://github.com/Seluj78) ([`b4e0b58`](https://github.com/agent-of-empires/agent-of-empires/commit/b4e0b58f3e73aecaaab500c0383001864853f384))
- **web:** Show spinner for plugin refresh actions (manual and auto) in [#2496](https://github.com/agent-of-empires/agent-of-empires/pull/2496) by [@Seluj78](https://github.com/Seluj78) ([`8193635`](https://github.com/agent-of-empires/agent-of-empires/commit/819363501a6dd2a6ed44abce04e9339efcaaf697))
- **cli:** Show trust/validation in plugin install output in [#2497](https://github.com/agent-of-empires/agent-of-empires/pull/2497) by [@Seluj78](https://github.com/Seluj78) ([`7f19ae4`](https://github.com/agent-of-empires/agent-of-empires/commit/7f19ae415faaa822278c4c318f492e27aca6373e))
- **plugin:** In-app capability-consent popup for plugin updates in [#2499](https://github.com/agent-of-empires/agent-of-empires/pull/2499) by [@Seluj78](https://github.com/Seluj78) ([`e785e52`](https://github.com/agent-of-empires/agent-of-empires/commit/e785e52056ed70942240db703da95f542a625a4c))
- **plugin:** Expose archived/snoozed flags on sessions.list in [#2505](https://github.com/agent-of-empires/agent-of-empires/pull/2505) by [@Seluj78](https://github.com/Seluj78) ([`dfe82aa`](https://github.com/agent-of-empires/agent-of-empires/commit/dfe82aa614bf96c5ff770acc269b34b76bcea9d7))
- **web:** Same-location pane splits in the right and bottom docks in [#2501](https://github.com/agent-of-empires/agent-of-empires/pull/2501) by [@Seluj78](https://github.com/Seluj78) ([`154503f`](https://github.com/agent-of-empires/agent-of-empires/commit/154503fd8d93b9fbd87d7b8d31be6673fbf7bd17))
- **session:** Configurable trash for deleted sessions with restore and purge in [#2502](https://github.com/agent-of-empires/agent-of-empires/pull/2502) by [@Seluj78](https://github.com/Seluj78) ([`ec54fdf`](https://github.com/agent-of-empires/agent-of-empires/commit/ec54fdf18a1b4226cdf30e2aade1e7d7d3e549fe))
- **plugin:** Screenshots and GIFs in the marketplace detail modal in [#2507](https://github.com/agent-of-empires/agent-of-empires/pull/2507) by [@Seluj78](https://github.com/Seluj78) ([`d368cc1`](https://github.com/agent-of-empires/agent-of-empires/commit/d368cc108c26248caaac4c2cfe854e106ea6268e))
- **plugins:** Install, uninstall, and update plugins from the dashboard in [#2508](https://github.com/agent-of-empires/agent-of-empires/pull/2508) by [@Seluj78](https://github.com/Seluj78) ([`b08ac43`](https://github.com/agent-of-empires/agent-of-empires/commit/b08ac43649528596490d67d73562b12f5ad90e91))
- 🗿🥚 (web + TUI) in [#2511](https://github.com/agent-of-empires/agent-of-empires/pull/2511) by [@Seluj78](https://github.com/Seluj78) ([`7ceaca7`](https://github.com/agent-of-empires/agent-of-empires/commit/7ceaca75c6e56fed1454ba82a20921a26b51c70b))
- **web:** Search session conversations from the command palette in [#2517](https://github.com/agent-of-empires/agent-of-empires/pull/2517) by [@Seluj78](https://github.com/Seluj78) ([`4b050b5`](https://github.com/agent-of-empires/agent-of-empires/commit/4b050b5917ae868cbfe5cd194788d160ce61f202))
- **web:** Move sidebar Trash to footer icon, order Projects below Snoozed & archived in [#2516](https://github.com/agent-of-empires/agent-of-empires/pull/2516) by [@Seluj78](https://github.com/Seluj78) ([`1cfe207`](https://github.com/agent-of-empires/agent-of-empires/commit/1cfe207d871a558042f5c4c78fa01f0539548fb5))
- **web:** Surface plugin row slots and panes on the mobile dashboard in [#2518](https://github.com/agent-of-empires/agent-of-empires/pull/2518) by [@Seluj78](https://github.com/Seluj78) ([`badd942`](https://github.com/agent-of-empires/agent-of-empires/commit/badd942622bd77285ae16fa16c74874d7379ab7b))
- **plugins:** Client-executed command actions, with open-ui-link in the cmd+k palette and keymap in [#2526](https://github.com/agent-of-empires/agent-of-empires/pull/2526) by [@Seluj78](https://github.com/Seluj78) ([`953932b`](https://github.com/agent-of-empires/agent-of-empires/commit/953932b700475a03f44122ed368d0b1cf41397e9))
- **worktree:** Relocate a session's worktree out of the active dir when trashed in [#2531](https://github.com/agent-of-empires/agent-of-empires/pull/2531) by [@Seluj78](https://github.com/Seluj78) ([`5672004`](https://github.com/agent-of-empires/agent-of-empires/commit/56720046616937efee4543630a4a78f50f3de61b))
- **plugins:** Show an update changelog before applying, in the web modal and TUI in [#2581](https://github.com/agent-of-empires/agent-of-empires/pull/2581) by [@Seluj78](https://github.com/Seluj78) ([`b149c9d`](https://github.com/agent-of-empires/agent-of-empires/commit/b149c9d21399d7db535c7cdc20cbc5463d603468))
- **web:** Scope Cmd+K palette results with category tabs in [#2589](https://github.com/agent-of-empires/agent-of-empires/pull/2589) by [@Seluj78](https://github.com/Seluj78) ([`300cf46`](https://github.com/agent-of-empires/agent-of-empires/commit/300cf46bbed5759a4cb9e3152a9004aadf311a37))
- **tui:** Add session.confirm_delete toggle to guard delete in [#2595](https://github.com/agent-of-empires/agent-of-empires/pull/2595) by [@Seluj78](https://github.com/Seluj78) ([`7dcda4b`](https://github.com/agent-of-empires/agent-of-empires/commit/7dcda4b5c8640a697c850206241f284684f6a2ed))
- **web:** Add Restore button to the trashed-session banner in [#2594](https://github.com/agent-of-empires/agent-of-empires/pull/2594) by [@Seluj78](https://github.com/Seluj78) ([`0c2aa9c`](https://github.com/agent-of-empires/agent-of-empires/commit/0c2aa9cc7161c5333dad7d1dc6fd03b72a2dae1c))
- **dashboard:** Serve session artifacts and stop dead /tmp transcript links in [#2598](https://github.com/agent-of-empires/agent-of-empires/pull/2598) by [@Seluj78](https://github.com/Seluj78) ([`1c768ba`](https://github.com/agent-of-empires/agent-of-empires/commit/1c768ba1ba8883228810eaac9410b2ed2e5c4577))



### New Contributors

- [@amanzainal](https://github.com/amanzainal) made their first contribution in [#2588](https://github.com/agent-of-empires/agent-of-empires/pull/2588)
- [@CoreInfusion](https://github.com/CoreInfusion) made their first contribution in [#2556](https://github.com/agent-of-empires/agent-of-empires/pull/2556)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.11.3...v1.12.0
## [1.11.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.11.3) - 2026-06-26



### Bug Fixes

- **session:** Delete workspace dir when removing a multi-repo session in [#2369](https://github.com/agent-of-empires/agent-of-empires/pull/2369) by [@Seluj78](https://github.com/Seluj78) ([`9485e69`](https://github.com/agent-of-empires/agent-of-empires/commit/9485e69e5e1a811e90ba0816dcba2acd3985776d))
- **web:** Sidebar project badge counts only live workspaces, not archived/snoozed in [#2373](https://github.com/agent-of-empires/agent-of-empires/pull/2373) by [@Seluj78](https://github.com/Seluj78) ([`afc4211`](https://github.com/agent-of-empires/agent-of-empires/commit/afc4211ffaa2e1edbe435b73f654882ef33dc3e3))
- **acp:** Self-heal a quiet between-prompt turn with an expired wake in [#2377](https://github.com/agent-of-empires/agent-of-empires/pull/2377) by [@Seluj78](https://github.com/Seluj78) ([`3499cfd`](https://github.com/agent-of-empires/agent-of-empires/commit/3499cfd1d21399f40ba1bc6d42639b887eea313e))
- **acp:** Demote premature orphan cancel to prompt_complete on late cost frame in [#2378](https://github.com/agent-of-empires/agent-of-empires/pull/2378) by [@Seluj78](https://github.com/Seluj78) ([`98278fb`](https://github.com/agent-of-empires/agent-of-empires/commit/98278fb1241357e2b4c8902fe42379dd66c02600))
- **session:** Preserve slashes in title-derived branch names in [#2379](https://github.com/agent-of-empires/agent-of-empires/pull/2379) by [@Seluj78](https://github.com/Seluj78) ([`296f210`](https://github.com/agent-of-empires/agent-of-empires/commit/296f21064b2f099568d989a853fa4b4c4d73bf67))
- **kiro:** Launch via `chat` subcommand and support user-selected agents in [#2382](https://github.com/agent-of-empires/agent-of-empires/pull/2382) by [@MatthewWolff](https://github.com/MatthewWolff) ([`3d162d9`](https://github.com/agent-of-empires/agent-of-empires/commit/3d162d908a72b726a6049fa8d6d436fe1adb3424))
- **tui:** Stabilize live capture worker empty capture test in [#2390](https://github.com/agent-of-empires/agent-of-empires/pull/2390) by [@snvtac](https://github.com/snvtac) ([`d2ad16b`](https://github.com/agent-of-empires/agent-of-empires/commit/d2ad16bf64a62cb31503fa9313f138567bfe28e0))
- **kiro:** Resolve --agent hooks target by name field, not filename in [#2395](https://github.com/agent-of-empires/agent-of-empires/pull/2395) by [@MatthewWolff](https://github.com/MatthewWolff) ([`83a34ac`](https://github.com/agent-of-empires/agent-of-empires/commit/83a34accd24b45ed700193569c509a176114cc81))
- **session:** Publish captured sid to live tmux pane in [#2361](https://github.com/agent-of-empires/agent-of-empires/pull/2361) by [@snvtac](https://github.com/snvtac) ([`d4610b9`](https://github.com/agent-of-empires/agent-of-empires/commit/d4610b9ead7395539b1cbc17d94e70032317a4df))
- **web:** Paste with Ctrl+V and copy with Ctrl+Shift+C in the live terminal in [#2409](https://github.com/agent-of-empires/agent-of-empires/pull/2409) by [@njbrake](https://github.com/njbrake) ([`2ee0021`](https://github.com/agent-of-empires/agent-of-empires/commit/2ee002127fda57d18095d930a927d60670bc1030))
- **tui:** Forward wheel as arrow keys for alt-screen apps without mouse tracking in [#2411](https://github.com/agent-of-empires/agent-of-empires/pull/2411) by [@njbrake](https://github.com/njbrake) ([`9208eab`](https://github.com/agent-of-empires/agent-of-empires/commit/9208eab3bb7a0351d026bd23072625d25a1521e6))
- **tui:** Scroll alt-screen agents in passive preview, send PgUp/PgDn in [#2417](https://github.com/agent-of-empires/agent-of-empires/pull/2417) by [@njbrake](https://github.com/njbrake) ([`9ba95ab`](https://github.com/agent-of-empires/agent-of-empires/commit/9ba95ab835a200f004aed259110274814601349e))
- **sandbox:** Pin container workdir so exec survives worktree git-linkage breaks in [#2418](https://github.com/agent-of-empires/agent-of-empires/pull/2418) by [@njbrake](https://github.com/njbrake) ([`ac48296`](https://github.com/agent-of-empires/agent-of-empires/commit/ac48296c69578407b07b2150d78299831d1bd029))
- **web:** Default the new-session worktree toggle to worktree.enabled in [#2424](https://github.com/agent-of-empires/agent-of-empires/pull/2424) by [@Seluj78](https://github.com/Seluj78) ([`4ee0875`](https://github.com/agent-of-empires/agent-of-empires/commit/4ee0875cefa59382a81813c4a5c75b886e064605))
- **hooks:** Leave Running via Claude idle_prompt + StopFailure hooks in [#2429](https://github.com/agent-of-empires/agent-of-empires/pull/2429) by [@njbrake](https://github.com/njbrake) ([`6e1272e`](https://github.com/agent-of-empires/agent-of-empires/commit/6e1272e36e02f13096a67b274de7882672a82b63))
- **acp:** Surface OpenCode prompt runtime errors in [#2427](https://github.com/agent-of-empires/agent-of-empires/pull/2427) by [@Seluj78](https://github.com/Seluj78) ([`57b6cf0`](https://github.com/agent-of-empires/agent-of-empires/commit/57b6cf0f07793bfd16b4433c5b7f6efc13132e09))
- **serve:** Reject native title prompt echoes in [#2430](https://github.com/agent-of-empires/agent-of-empires/pull/2430) by [@Seluj78](https://github.com/Seluj78) ([`a543e8e`](https://github.com/agent-of-empires/agent-of-empires/commit/a543e8e58eaf5822006fc45d166a125c9d816abd))
- **git:** Lock aoe-created worktrees so a cross-boundary prune can't reap them in [#2440](https://github.com/agent-of-empires/agent-of-empires/pull/2440) by [@njbrake](https://github.com/njbrake) ([`9cb1476`](https://github.com/agent-of-empires/agent-of-empires/commit/9cb147605b8e447aeaebc38662813da9bff9bb0f))
- **web:** Make structured-view code blocks horizontally scrollable in [#2444](https://github.com/agent-of-empires/agent-of-empires/pull/2444) by [@Seluj78](https://github.com/Seluj78) ([`d1adb0d`](https://github.com/agent-of-empires/agent-of-empires/commit/d1adb0d057d3f2edee31405105793406c8f88262))
- **hooks:** Recover Claude session to Idle after an Esc interrupt in [#2449](https://github.com/agent-of-empires/agent-of-empires/pull/2449) by [@njbrake](https://github.com/njbrake) ([`7351550`](https://github.com/agent-of-empires/agent-of-empires/commit/735155064c563bc5cefcdc48a521f5505a920bb3))
- **tui:** Keep interior spacing in vt100 live preview (regression from #2433) in [#2448](https://github.com/agent-of-empires/agent-of-empires/pull/2448) by [@njbrake](https://github.com/njbrake) ([`14877c5`](https://github.com/agent-of-empires/agent-of-empires/commit/14877c5893ab93b3298bd1e27f792dd432ef00f1))


### Features

- **plugins:** Minimal plugin core (registry + enable/disable) in [#2311](https://github.com/agent-of-empires/agent-of-empires/pull/2311) by [@njbrake](https://github.com/njbrake) ([`ea69911`](https://github.com/agent-of-empires/agent-of-empires/commit/ea699113e28bfe0ea0ac3d260ab72787194c7662))
- **plugins:** Per-session plugin_meta + persisted plugin settings (#2091) in [#2368](https://github.com/agent-of-empires/agent-of-empires/pull/2368) by [@Seluj78](https://github.com/Seluj78) ([`a082f1b`](https://github.com/agent-of-empires/agent-of-empires/commit/a082f1bfd2e03c21cb2e94751033c94f5c7c937b))
- **plugins:** Manifest contribution schema, capability grants, external install + lockfile in [#2375](https://github.com/agent-of-empires/agent-of-empires/pull/2375) by [@Seluj78](https://github.com/Seluj78) ([`f465980`](https://github.com/agent-of-empires/agent-of-empires/commit/f465980ca708e890db7e83b08e096480ee7cc9f1))
- **plugins:** Featured/curated index + integrity hashing in [#2388](https://github.com/agent-of-empires/agent-of-empires/pull/2388) by [@Seluj78](https://github.com/Seluj78) ([`b1c8ce0`](https://github.com/agent-of-empires/agent-of-empires/commit/b1c8ce05e91418eb87011c3d2de19fd067c2d515))
- **plugin:** Tier 1 worker host: runtime resolution, ndjson worker protocol, capability-gated API, NoSandbox in [#2387](https://github.com/agent-of-empires/agent-of-empires/pull/2387) by [@Seluj78](https://github.com/Seluj78) ([`560960d`](https://github.com/agent-of-empires/agent-of-empires/commit/560960d28e6a1d6198a449a779596c7ffdfc22f7))
- **plugins:** Tier 0 contribution registries (settings, themes, keybinds, CLI grafting) in [#2389](https://github.com/agent-of-empires/agent-of-empires/pull/2389) by [@Seluj78](https://github.com/Seluj78) ([`823b522`](https://github.com/agent-of-empires/agent-of-empires/commit/823b522113d876a4819667c33daee0b42d8812c5))
- **plugin:** Worker-facing config.get host RPC in [#2399](https://github.com/agent-of-empires/agent-of-empires/pull/2399) by [@Seluj78](https://github.com/Seluj78) ([`747abf4`](https://github.com/agent-of-empires/agent-of-empires/commit/747abf485608ba67575a0f9eceb95ba1c5bde58f))
- **acp:** Apply claude-agent-acp >=0.52 native session title push, skip redundant smart_rename one-shot in [#2400](https://github.com/agent-of-empires/agent-of-empires/pull/2400) by [@Seluj78](https://github.com/Seluj78) ([`5948bc1`](https://github.com/agent-of-empires/agent-of-empires/commit/5948bc142956e295f94c4015f9882bdcde99953a))
- **tui:** Reassure that updating won't tear down running sessions in [#2408](https://github.com/agent-of-empires/agent-of-empires/pull/2408) by [@njbrake](https://github.com/njbrake) ([`4af658c`](https://github.com/agent-of-empires/agent-of-empires/commit/4af658c9a440ffe7fa9e21c77a0bab73f72ba838))
- **web:** Live terminal polish (bottom padding + crisp Safari fonts), fix xtask dev serve build in [#2412](https://github.com/agent-of-empires/agent-of-empires/pull/2412) by [@njbrake](https://github.com/njbrake) ([`e82f787`](https://github.com/agent-of-empires/agent-of-empires/commit/e82f787e9e2c66e64c6261901bdbd074220ff8cd))
- **plugin:** Run command-worker build steps for interpreted/venv workers in [#2406](https://github.com/agent-of-empires/agent-of-empires/pull/2406) by [@Seluj78](https://github.com/Seluj78) ([`f0dc777`](https://github.com/agent-of-empires/agent-of-empires/commit/f0dc777634ed78fec68e5fdbaa4ba1b99ae5d5ea))
- **plugins:** Plugin UI extension points (host-rendered slots over capability-gated RPCs) in [#2405](https://github.com/agent-of-empires/agent-of-empires/pull/2405) by [@Seluj78](https://github.com/Seluj78) ([`5d1d399`](https://github.com/agent-of-empires/agent-of-empires/commit/5d1d399bb11cff1efcef3cdac1eb31c033041797))
- **plugins:** Dockable pane tool-windows, activity bar, and pane actions in [#2432](https://github.com/agent-of-empires/agent-of-empires/pull/2432) by [@Seluj78](https://github.com/Seluj78) ([`1d9fb8b`](https://github.com/agent-of-empires/agent-of-empires/commit/1d9fb8bdbe67c5046d6fadcb34445ff420e5aeae))
- **tui:** Default live preview to in-process vt100 over tmux pipe-pane in [#2433](https://github.com/agent-of-empires/agent-of-empires/pull/2433) by [@njbrake](https://github.com/njbrake) ([`24716de`](https://github.com/agent-of-empires/agent-of-empires/commit/24716dee70180fc22d4acd93292d06883e246047))
- **tui:** Forward mouse clicks and drags to the live agent in live-send in [#2422](https://github.com/agent-of-empires/agent-of-empires/pull/2422) by [@njbrake](https://github.com/njbrake) ([`821f00c`](https://github.com/agent-of-empires/agent-of-empires/commit/821f00c7fe6b21fd9092e71d6419dcfaab66cdf6))
- **tui:** Interactive preview pane (mouse forwarding, smooth scroll, edge autoscroll, double-click attach) in [#2425](https://github.com/agent-of-empires/agent-of-empires/pull/2425) by [@njbrake](https://github.com/njbrake) ([`cd23d50`](https://github.com/agent-of-empires/agent-of-empires/commit/cd23d505f0e8b12318c17a1f175377dfd6e248da))



### New Contributors

- [@snvtac](https://github.com/snvtac) made their first contribution in [#2361](https://github.com/agent-of-empires/agent-of-empires/pull/2361)
- [@MatthewWolff](https://github.com/MatthewWolff) made their first contribution in [#2395](https://github.com/agent-of-empires/agent-of-empires/pull/2395)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.11.2...v1.11.3
## [1.11.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.11.2) - 2026-06-24



### Bug Fixes

- **release:** Drop obsolete clawhub publish.js sed workaround in [#2269](https://github.com/agent-of-empires/agent-of-empires/pull/2269) by [@njbrake](https://github.com/njbrake) ([`f5b535f`](https://github.com/agent-of-empires/agent-of-empires/commit/f5b535f296e0f53072975a32d5a902ca2e8c107e))
- **hooks:** Harden /tmp/aoe-hooks against TOCTOU and symlink attacks on multi-tenant hosts in [#2221](https://github.com/agent-of-empires/agent-of-empires/pull/2221) by [@jerome-benoit](https://github.com/jerome-benoit) ([`85ba40f`](https://github.com/agent-of-empires/agent-of-empires/commit/85ba40f2f8c5a3842eb84e6fd9f7e6f6892cf201))
- **web:** Raise new-session wizard above the tooltip layer on mobile in [#2259](https://github.com/agent-of-empires/agent-of-empires/pull/2259) by [@Seluj78](https://github.com/Seluj78) ([`6112575`](https://github.com/agent-of-empires/agent-of-empires/commit/6112575c57ee9e5c0e0cba6c1992db7b23cbafaf))
- **web:** Auto-dismiss stuck "Waking…" banner after the wake fires in [#2261](https://github.com/agent-of-empires/agent-of-empires/pull/2261) by [@Seluj78](https://github.com/Seluj78) ([`cbff94e`](https://github.com/agent-of-empires/agent-of-empires/commit/cbff94e9116d71f0c6e5a1dcee75f18bbc3b1865))
- **serve:** Flip sidebar dot to Running on agent activity in [#2264](https://github.com/agent-of-empires/agent-of-empires/pull/2264) by [@Seluj78](https://github.com/Seluj78) ([`d154304`](https://github.com/agent-of-empires/agent-of-empires/commit/d154304bacd807a2caa51ce6d3df7c3acef505d6))
- **serve:** Tied-worktree rename no longer crash-loops the structured-view worker in [#2271](https://github.com/agent-of-empires/agent-of-empires/pull/2271) by [@Seluj78](https://github.com/Seluj78) ([`19474a1`](https://github.com/agent-of-empires/agent-of-empires/commit/19474a1dac9684a59394fd43fc50ed7c0db00872))
- **migrations:** Route all persistent writes through atomic_write in [#2272](https://github.com/agent-of-empires/agent-of-empires/pull/2272) by [@jerome-benoit](https://github.com/jerome-benoit) ([`4310710`](https://github.com/agent-of-empires/agent-of-empires/commit/43107109e588552f164a6300fb83a9b3779686e5))
- **tui:** Clear context-menu highlight when the cursor leaves every item in [#2275](https://github.com/agent-of-empires/agent-of-empires/pull/2275) by [@njbrake](https://github.com/njbrake) ([`1136baa`](https://github.com/agent-of-empires/agent-of-empires/commit/1136baa6e5baee245c653ca657d3178022d913f8))
- **hooks:** Atomic + symlink-following writes for user-symlinked configs in [#2265](https://github.com/agent-of-empires/agent-of-empires/pull/2265) by [@jerome-benoit](https://github.com/jerome-benoit) ([`5975387`](https://github.com/agent-of-empires/agent-of-empires/commit/59753871b832d2753aa2e443f85a1053ff56ee05))
- **tui:** Hold a fresh manual unread for the current visit in [#2284](https://github.com/agent-of-empires/agent-of-empires/pull/2284) by [@njbrake](https://github.com/njbrake) ([`2486c27`](https://github.com/agent-of-empires/agent-of-empires/commit/2486c2754aaee5313a0771ff371e194ccb0d0c39))
- **hooks:** Tighten parse-error signaling and marker matching in [#2278](https://github.com/agent-of-empires/agent-of-empires/pull/2278) by [@jerome-benoit](https://github.com/jerome-benoit) ([`bdc792e`](https://github.com/agent-of-empires/agent-of-empires/commit/bdc792ea07ded54000c2be9f8c0181c020328005))
- **session:** Keep unread rank from reviving sunk rows in [#2280](https://github.com/agent-of-empires/agent-of-empires/pull/2280) by [@jerome-benoit](https://github.com/jerome-benoit) ([`73db5c2`](https://github.com/agent-of-empires/agent-of-empires/commit/73db5c2391f330b46ff1c529a03eb92b09b9d16a))
- Honor yolo/auto-approve for codex sessions (full-access mode) in [#2289](https://github.com/agent-of-empires/agent-of-empires/pull/2289) by [@gilbertl](https://github.com/gilbertl) ([`7fe63e5`](https://github.com/agent-of-empires/agent-of-empires/commit/7fe63e50b2620c410a8f6b462520fbcb5404384c))
- **tui:** Exit live-send before tmux attach on double-click in [#2293](https://github.com/agent-of-empires/agent-of-empires/pull/2293) by [@njbrake](https://github.com/njbrake) ([`a561584`](https://github.com/agent-of-empires/agent-of-empires/commit/a5615849648fbf992350bc4725aca0b4eacad67f))
- **theme:** Tokyo-night-storm unread brighter than waiting on dark bg in [#2297](https://github.com/agent-of-empires/agent-of-empires/pull/2297) by [@jerome-benoit](https://github.com/jerome-benoit) ([`7fb21c6`](https://github.com/agent-of-empires/agent-of-empires/commit/7fb21c6c9cedad2028a1d72ef9a2c247918a3d1f))
- **tui:** Address PR #2294 review follow-ups (hover staleness, persistence logging, docs) in [#2299](https://github.com/agent-of-empires/agent-of-empires/pull/2299) by [@njbrake](https://github.com/njbrake) ([`ff0a2f1`](https://github.com/agent-of-empires/agent-of-empires/commit/ff0a2f1c5323af6441539a4f4c50f45471ee1533))
- **acp:** Stop agent messages rendering twice from leaked consolidated chunk in [#2308](https://github.com/agent-of-empires/agent-of-empires/pull/2308) by [@Seluj78](https://github.com/Seluj78) ([`f173e78`](https://github.com/agent-of-empires/agent-of-empires/commit/f173e783b79a78c4e97293452f8bbc4f572beacb))
- **telemetry:** Recover plan-mode signal, retire orphaned view_toggles in [#2309](https://github.com/agent-of-empires/agent-of-empires/pull/2309) by [@Seluj78](https://github.com/Seluj78) ([`5f70511`](https://github.com/agent-of-empires/agent-of-empires/commit/5f705119e77f37a29ce788fb62b2241444422930))
- **web:** Keep sub-agent Task with its children at the history window cut in [#2314](https://github.com/agent-of-empires/agent-of-empires/pull/2314) by [@Seluj78](https://github.com/Seluj78) ([`b96c7ba`](https://github.com/agent-of-empires/agent-of-empires/commit/b96c7ba87876f90223b3eddd5ffac8eba3a67ca7))
- **hooks:** Preserve foreign keys and skip rewrite when state is clean in [#2295](https://github.com/agent-of-empires/agent-of-empires/pull/2295) by [@jerome-benoit](https://github.com/jerome-benoit) ([`0bd14d8`](https://github.com/agent-of-empires/agent-of-empires/commit/0bd14d85d311c99a641f1f16c6c640be49be5b06))
- **session:** Rescan live session id on resume across tracked agents in [#2298](https://github.com/agent-of-empires/agent-of-empires/pull/2298) by [@jerome-benoit](https://github.com/jerome-benoit) ([`1ca619f`](https://github.com/agent-of-empires/agent-of-empires/commit/1ca619f24f402bdc10cc248fbdaf1fc25b3383b9))
- **web:** Sidebar Shift+click range after plain click, and move bulk triage to the right-click menu in [#2315](https://github.com/agent-of-empires/agent-of-empires/pull/2315) by [@Seluj78](https://github.com/Seluj78) ([`eeb5db5`](https://github.com/agent-of-empires/agent-of-empires/commit/eeb5db5d059f4fb472e5b8da3070199b03bdc25a))
- **serve:** Make structured-view smart-rename observable and robust in [#2266](https://github.com/agent-of-empires/agent-of-empires/pull/2266) by [@Seluj78](https://github.com/Seluj78) ([`2302907`](https://github.com/agent-of-empires/agent-of-empires/commit/230290784b15982192e3b942bc76681ae2c3c62f))
- **serve:** Silence past-due wakeup trace spam and skip lookups for archived sessions in [#2327](https://github.com/agent-of-empires/agent-of-empires/pull/2327) by [@Seluj78](https://github.com/Seluj78) ([`3bfff9f`](https://github.com/agent-of-empires/agent-of-empires/commit/3bfff9f101983a167dbd7bf05925b1bd14aa9679))
- **web:** Self-heal zombie structured-view WebSocket behind a proxy in [#2324](https://github.com/agent-of-empires/agent-of-empires/pull/2324) by [@Seluj78](https://github.com/Seluj78) ([`3f89f85`](https://github.com/agent-of-empires/agent-of-empires/commit/3f89f85cc4399ba2da791eba9b78707ed92ebaa1))
- **acp:** End agent-initiated turns that run with no driving prompt in [#2326](https://github.com/agent-of-empires/agent-of-empires/pull/2326) by [@Seluj78](https://github.com/Seluj78) ([`7287d3e`](https://github.com/agent-of-empires/agent-of-empires/commit/7287d3e18e331007bfcbfb573088f5eb735b85c3))
- **web:** Smooth mobile live-view scrollback + virtualize rows in [#2331](https://github.com/agent-of-empires/agent-of-empires/pull/2331) by [@njbrake](https://github.com/njbrake) ([`2e2e7c3`](https://github.com/agent-of-empires/agent-of-empires/commit/2e2e7c37ae45cf50582019163f7acb754bdd4371))
- **acp:** Stop agent messages rendering twice from leaked consolidated chunk with absent id in [#2334](https://github.com/agent-of-empires/agent-of-empires/pull/2334) by [@Seluj78](https://github.com/Seluj78) ([`dcb9a5b`](https://github.com/agent-of-empires/agent-of-empires/commit/dcb9a5b804ded3e7a847d9795e2d8849364fde42))
- **web:** Render empty TodoWrite clears as a todos card, not a blank think card in [#2336](https://github.com/agent-of-empires/agent-of-empires/pull/2336) by [@Seluj78](https://github.com/Seluj78) ([`01107fb`](https://github.com/agent-of-empires/agent-of-empires/commit/01107fbe18ae87fad78ea54fc4d76977ed298ca9))
- **tui:** Treat Ctrl+J (bare LF) as a newline in agent message inputs in [#2342](https://github.com/agent-of-empires/agent-of-empires/pull/2342) by [@Eric162](https://github.com/Eric162) ([`76bf392`](https://github.com/agent-of-empires/agent-of-empires/commit/76bf3924fc019e4b5d46c289b2469a75bc9c7471))
- **tui:** Scope group identity by profile to stop same-named group key conflicts in [#2343](https://github.com/agent-of-empires/agent-of-empires/pull/2343) by [@Eric162](https://github.com/Eric162) ([`594887d`](https://github.com/agent-of-empires/agent-of-empires/commit/594887d5ee947eaff519846ad8e6808ce9bd800d))
- **session:** Prefer authoritative hook sidecar over mtime scan on Claude resume in [#2345](https://github.com/agent-of-empires/agent-of-empires/pull/2345) by [@lamdor](https://github.com/lamdor) ([`a455987`](https://github.com/agent-of-empires/agent-of-empires/commit/a45598734fd03cdf1d0a6368b1a5c2b11bb1828f))
- **tui:** Persist project-mode folder collapse state across restarts in [#2357](https://github.com/agent-of-empires/agent-of-empires/pull/2357) by [@njbrake](https://github.com/njbrake) ([`7b17d43`](https://github.com/agent-of-empires/agent-of-empires/commit/7b17d43a96bbe01fb892ce7a017ca96cd791927d))


### Features

- **acp:** One-click adapter update clears every blocked session in [#2263](https://github.com/agent-of-empires/agent-of-empires/pull/2263) by [@Seluj78](https://github.com/Seluj78) ([`502ff50`](https://github.com/agent-of-empires/agent-of-empires/commit/502ff503f5b513ee3ccba0ea4c3e6fcc83e5574d))
- **serve:** Show a "monitoring" indicator for sessions parked on a Monitor tool in [#2270](https://github.com/agent-of-empires/agent-of-empires/pull/2270) by [@Seluj78](https://github.com/Seluj78) ([`e0d394d`](https://github.com/agent-of-empires/agent-of-empires/commit/e0d394dcf264ad6d8f33b2c3b8808666d53b5f5d))
- Unread session state (TUI + web dashboard) in [#2088](https://github.com/agent-of-empires/agent-of-empires/pull/2088) by [@Eric162](https://github.com/Eric162) ([`1dddf7e`](https://github.com/agent-of-empires/agent-of-empires/commit/1dddf7ec13e78681befc0dab6d6b80c339a17cbc))
- **tui:** Collapsible sidebar + clickable footer toolbar (and fix config-save screen flicker) in [#2294](https://github.com/agent-of-empires/agent-of-empires/pull/2294) by [@njbrake](https://github.com/njbrake) ([`425227b`](https://github.com/agent-of-empires/agent-of-empires/commit/425227b7a5994bf228fefde3617f49e2394bdd8b))
- **tui:** Tips system with badge, overlay, and an earned tip (#2262) in [#2282](https://github.com/agent-of-empires/agent-of-empires/pull/2282) by [@njbrake](https://github.com/njbrake) ([`da78adf`](https://github.com/agent-of-empires/agent-of-empires/commit/da78adfcce79977b80bf86998573400828a9ab3f))
- **acp:** Import existing Claude Code sessions into the structured view in [#2330](https://github.com/agent-of-empires/agent-of-empires/pull/2330) by [@Seluj78](https://github.com/Seluj78) ([`3f53343`](https://github.com/agent-of-empires/agent-of-empires/commit/3f533437ec0e67794f53da1a0ad4e646e7414222))
- **web:** Copy session id from the About modal in [#2328](https://github.com/agent-of-empires/agent-of-empires/pull/2328) by [@Seluj78](https://github.com/Seluj78) ([`aaf2937`](https://github.com/agent-of-empires/agent-of-empires/commit/aaf293781237bf9c43e8f8005d1174fd4fc73189))
- **web:** Surface the tips system on the dashboard as a tip-of-the-day in [#2332](https://github.com/agent-of-empires/agent-of-empires/pull/2332) by [@Seluj78](https://github.com/Seluj78) ([`05bbe80`](https://github.com/agent-of-empires/agent-of-empires/commit/05bbe80967524d88b475aaff47509b0bc7ad5891))
- **web:** Scroll structured-view transcript file links to the cited line in [#2338](https://github.com/agent-of-empires/agent-of-empires/pull/2338) by [@Seluj78](https://github.com/Seluj78) ([`06b0b74`](https://github.com/agent-of-empires/agent-of-empires/commit/06b0b74e7904daa4d4d14373aa3c704af62e3612))
- **acp:** Require opencode 1.16.0 and humanize permission approval titles in [#2339](https://github.com/agent-of-empires/agent-of-empires/pull/2339) by [@Seluj78](https://github.com/Seluj78) ([`05340c9`](https://github.com/agent-of-empires/agent-of-empires/commit/05340c955477a47b1622d031606779dde93a0cbe))
- **serve,web:** Show full file contents for unchanged cited files in [#2340](https://github.com/agent-of-empires/agent-of-empires/pull/2340) by [@Seluj78](https://github.com/Seluj78) ([`437ca6f`](https://github.com/agent-of-empires/agent-of-empires/commit/437ca6fb1e6270f2b1eb0fa6f43b992612f720fd))
- **smart-rename:** Per-CLI rename agent, manual re-trigger, and reliability fixes in [#2350](https://github.com/agent-of-empires/agent-of-empires/pull/2350) by [@Seluj78](https://github.com/Seluj78) ([`8819173`](https://github.com/agent-of-empires/agent-of-empires/commit/8819173377ebd5ee9f64fe1d4e0aeffb53f013ed))
- **hooks:** Flip Codex hook storage from config.toml to hooks.json in [#2353](https://github.com/agent-of-empires/agent-of-empires/pull/2353) by [@jerome-benoit](https://github.com/jerome-benoit) ([`013640d`](https://github.com/agent-of-empires/agent-of-empires/commit/013640d8bf0358049a7dc21c7818095defad152e))
- **web:** Flatten nested group names instead of truncating to leaf in [#2335](https://github.com/agent-of-empires/agent-of-empires/pull/2335) by [@Seluj78](https://github.com/Seluj78) ([`92bae24`](https://github.com/agent-of-empires/agent-of-empires/commit/92bae24e0c62979fb82016ac3d017bfcf070f5bb))


### Performance

- **serve:** Set MissedTickBehavior::Delay on status_poll_loop interval (#2305) in [#2307](https://github.com/agent-of-empires/agent-of-empires/pull/2307) by [@jerome-benoit](https://github.com/jerome-benoit) ([`43dfbf6`](https://github.com/agent-of-empires/agent-of-empires/commit/43dfbf6781965ca585e1feeac54d388de1fe129f))



### New Contributors

- [@lamdor](https://github.com/lamdor) made their first contribution in [#2345](https://github.com/agent-of-empires/agent-of-empires/pull/2345)
- [@gilbertl](https://github.com/gilbertl) made their first contribution in [#2289](https://github.com/agent-of-empires/agent-of-empires/pull/2289)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.11.1...v1.11.2
## [1.11.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.11.1) - 2026-06-17



### Bug Fixes

- **web:** Keep structured-view composer above the iOS soft keyboard in [#2014](https://github.com/agent-of-empires/agent-of-empires/pull/2014) by [@njbrake](https://github.com/njbrake) ([`d5741f3`](https://github.com/agent-of-empires/agent-of-empires/commit/d5741f3b59089ccf4d2537636025afcdd571c974))
- **tui:** Advance the cursor to the next session on archive in [#2107](https://github.com/agent-of-empires/agent-of-empires/pull/2107) by [@njbrake](https://github.com/njbrake) ([`5d9c3c2`](https://github.com/agent-of-empires/agent-of-empires/commit/5d9c3c22b9b6773b6a4feb9069f61872c81d96ef))
- Block tied-worktree rename while a sandbox container holds the mount in [#2117](https://github.com/agent-of-empires/agent-of-empires/pull/2117) by [@njbrake](https://github.com/njbrake) ([`e6ffdab`](https://github.com/agent-of-empires/agent-of-empires/commit/e6ffdabfc00f20ba366abad7fb24b4324fd3dab2))
- **session:** Skip a corrupt row in Storage::load in [#2119](https://github.com/agent-of-empires/agent-of-empires/pull/2119) ([`7e877a8`](https://github.com/agent-of-empires/agent-of-empires/commit/7e877a82da469a260eec2b43f35a7d1443f89774))
- **tui:** Forward the wheel to full-screen live-send agents instead of dead scrollback in [#2123](https://github.com/agent-of-empires/agent-of-empires/pull/2123) by [@njbrake](https://github.com/njbrake) ([`884186a`](https://github.com/agent-of-empires/agent-of-empires/commit/884186a8db0438d4a4fd028c81a5962d86a4df27))
- **serve:** Run session deletion bookkeeping in a detached task in [#2127](https://github.com/agent-of-empires/agent-of-empires/pull/2127) by [@Seluj78](https://github.com/Seluj78) ([`bac8cd7`](https://github.com/agent-of-empires/agent-of-empires/commit/bac8cd76fcf6840367bc44f91984183675335acd))
- **web:** Suppress working spinner while a question or approval card is pending in [#2151](https://github.com/agent-of-empires/agent-of-empires/pull/2151) by [@Seluj78](https://github.com/Seluj78) ([`823880a`](https://github.com/agent-of-empires/agent-of-empires/commit/823880a45688ad9cce20954afb174f3655926995))
- **recovery:** Propagate on_launch hook timeouts as Status::Error in [#2169](https://github.com/agent-of-empires/agent-of-empires/pull/2169) by [@jerome-benoit](https://github.com/jerome-benoit) ([`0a1f374`](https://github.com/agent-of-empires/agent-of-empires/commit/0a1f3747a2858315ad2192690e9d174632c6bfa4))
- **nix:** Pin rustc via rust-overlay so the Cachix build tracks stable in [#2181](https://github.com/agent-of-empires/agent-of-empires/pull/2181) by [@njbrake](https://github.com/njbrake) ([`c6d7394`](https://github.com/agent-of-empires/agent-of-empires/commit/c6d7394550a742f20f2e26e36e1f7882cdbd1f02))
- **hooks:** Rewrite installed hook strings on startup so existing agent configs pick up shell hardening in [#2168](https://github.com/agent-of-empires/agent-of-empires/pull/2168) by [@jerome-benoit](https://github.com/jerome-benoit) ([`bcc809f`](https://github.com/agent-of-empires/agent-of-empires/commit/bcc809f07367b76fcb6bbd2614ec96637506abc0))
- **web:** Clean and markdown-render synthesize-mode memory recall card in [#2165](https://github.com/agent-of-empires/agent-of-empires/pull/2165) by [@Seluj78](https://github.com/Seluj78) ([`86116a5`](https://github.com/agent-of-empires/agent-of-empires/commit/86116a5738362a96a13d5733a280b22cba729691))
- **web:** Name diff base in empty changes panel in [#2180](https://github.com/agent-of-empires/agent-of-empires/pull/2180) by [@Seluj78](https://github.com/Seluj78) ([`0f79b25`](https://github.com/agent-of-empires/agent-of-empires/commit/0f79b257b9fab477c6de5e21ca3c2968b0007b46))
- **web:** Render structured-view tool-card file paths repo-relative in [#2162](https://github.com/agent-of-empires/agent-of-empires/pull/2162) by [@Seluj78](https://github.com/Seluj78) ([`61c7fa2`](https://github.com/agent-of-empires/agent-of-empires/commit/61c7fa2ead1d0119ca40981f4a9c856b193486cf))
- **acp:** Stop silent-orphan watchdog killing monitor turns in [#2183](https://github.com/agent-of-empires/agent-of-empires/pull/2183) by [@Seluj78](https://github.com/Seluj78) ([`a20b130`](https://github.com/agent-of-empires/agent-of-empires/commit/a20b1307e8a1216f190b73adc957fa47a8770b3e))
- **serve:** Persist recent projects so a deleted-session project stays in the wizard in [#2157](https://github.com/agent-of-empires/agent-of-empires/pull/2157) by [@Seluj78](https://github.com/Seluj78) ([`1e81784`](https://github.com/agent-of-empires/agent-of-empires/commit/1e817845b477d1a6882c445072337857a21c114f))
- **session:** Tear down all tmux sessions on archive in [#2179](https://github.com/agent-of-empires/agent-of-empires/pull/2179) by [@jerome-benoit](https://github.com/jerome-benoit) ([`42eb3b1`](https://github.com/agent-of-empires/agent-of-empires/commit/42eb3b1a136254ee72476449eef8107113699f70))
- **git:** Diff against origin tip when local base is stale in [#2194](https://github.com/agent-of-empires/agent-of-empires/pull/2194) by [@Seluj78](https://github.com/Seluj78) ([`2a2ba24`](https://github.com/agent-of-empires/agent-of-empires/commit/2a2ba24cd0574b4d59e0cd8fd7753d76f178b512))
- **tui:** Clear screen without a cursor-position query in [#2204](https://github.com/agent-of-empires/agent-of-empires/pull/2204) by [@peteski22](https://github.com/peteski22) ([`9f040c6`](https://github.com/agent-of-empires/agent-of-empires/commit/9f040c6c30c5411a25ca2f644721256745dbb2f7))
- **tui:** Run session restart off the event loop in [#2202](https://github.com/agent-of-empires/agent-of-empires/pull/2202) by [@njbrake](https://github.com/njbrake) ([`716fcd3`](https://github.com/agent-of-empires/agent-of-empires/commit/716fcd37dec739f8ad343bc799ff56e0aeabcab7))
- **projects:** Unpin keeps the saved project; decouple pin from the registry in [#2225](https://github.com/agent-of-empires/agent-of-empires/pull/2225) by [@Seluj78](https://github.com/Seluj78) ([`443f4ba`](https://github.com/agent-of-empires/agent-of-empires/commit/443f4baa76d8a0911a8cce1c1a3d3a46eebff2f2))
- **session:** Keep archived sessions out of Error when their tmux is gone in [#2227](https://github.com/agent-of-empires/agent-of-empires/pull/2227) by [@Seluj78](https://github.com/Seluj78) ([`073a2a6`](https://github.com/agent-of-empires/agent-of-empires/commit/073a2a62bf8ef71e1a3981fecceb7699d8c0f043))
- **acp:** Reliable structured-view stop, turn-end, and session recovery in [#2239](https://github.com/agent-of-empires/agent-of-empires/pull/2239) by [@Seluj78](https://github.com/Seluj78) ([`17d5430`](https://github.com/agent-of-empires/agent-of-empires/commit/17d54303574d817c8d87fc4b331cc9734c4a8638))
- **serve:** Heal structured session status out of a stale Stopped in [#2253](https://github.com/agent-of-empires/agent-of-empires/pull/2253) by [@Seluj78](https://github.com/Seluj78) ([`6043a35`](https://github.com/agent-of-empires/agent-of-empires/commit/6043a35881a421499032e6e8917be11fb5cc7e86))
- **tui:** Keep diff file list selection visible in [#2254](https://github.com/agent-of-empires/agent-of-empires/pull/2254) by [@MTGVim](https://github.com/MTGVim) ([`679eebb`](https://github.com/agent-of-empires/agent-of-empires/commit/679eebbf11e5bb12f24aae217080de6151d4e1cc))
- **web:** Portal the sidebar tooltip so it is not clipped at the panel edge in [#2217](https://github.com/agent-of-empires/agent-of-empires/pull/2217) by [@Seluj78](https://github.com/Seluj78) ([`2306474`](https://github.com/agent-of-empires/agent-of-empires/commit/230647439bb86f713b9a8ddecbeeba564ba82a67))
- **web:** Tolerate finger jitter on sidebar long-press so the session menu opens on Android in [#2234](https://github.com/agent-of-empires/agent-of-empires/pull/2234) by [@Seluj78](https://github.com/Seluj78) ([`604797f`](https://github.com/agent-of-empires/agent-of-empires/commit/604797f67ff966161d3e166e22a5917fb0d34a32))
- **web:** Allow archive and snooze on pinned sessions in [#2235](https://github.com/agent-of-empires/agent-of-empires/pull/2235) by [@Seluj78](https://github.com/Seluj78) ([`b5cfa14`](https://github.com/agent-of-empires/agent-of-empires/commit/b5cfa14264816412811e0761b8cc83670cd14a00))
- **session:** Preserve sid on ambiguous resume failure in [#2224](https://github.com/agent-of-empires/agent-of-empires/pull/2224) by [@jerome-benoit](https://github.com/jerome-benoit) ([`33f4b2d`](https://github.com/agent-of-empires/agent-of-empires/commit/33f4b2dccb479b9091a061a0a6a9cf10017ca4e1))
- **web:** Differentiate the two new-session button tooltips in [#2215](https://github.com/agent-of-empires/agent-of-empires/pull/2215) by [@Seluj78](https://github.com/Seluj78) ([`70dd5c6`](https://github.com/agent-of-empires/agent-of-empires/commit/70dd5c6db8c208334862fed24fdc031ad42ccb28))


### Features

- **web:** Server-side UI state sync, session Stop action, and dashboard/dev polish in [#2106](https://github.com/agent-of-empires/agent-of-empires/pull/2106) by [@njbrake](https://github.com/njbrake) ([`5180953`](https://github.com/agent-of-empires/agent-of-empires/commit/5180953c1a58a2db7e7ceca20664fe93e98d723f))
- **acp:** AskUserQuestion in the web structured view via ACP elicitation in [#2100](https://github.com/agent-of-empires/agent-of-empires/pull/2100) by [@Seluj78](https://github.com/Seluj78) ([`6f036b3`](https://github.com/agent-of-empires/agent-of-empires/commit/6f036b389eae7f83fd6634e04edf3ffe3f4cbbdc))
- **file-watch:** Config live-reload migration; HomeView config kicks via watcher in [#1741](https://github.com/agent-of-empires/agent-of-empires/pull/1741) by [@jerome-benoit](https://github.com/jerome-benoit) ([`c366594`](https://github.com/agent-of-empires/agent-of-empires/commit/c366594238e8a30ac12de1dd68a8a5af456b2971))
- **file-watch:** Dispatch Action::SetTheme on watcher-driven config refresh in [#2116](https://github.com/agent-of-empires/agent-of-empires/pull/2116) by [@jerome-benoit](https://github.com/jerome-benoit) ([`20fb965`](https://github.com/agent-of-empires/agent-of-empires/commit/20fb965f4332aa8055cc6de1a4a385ccda348261))
- **tui:** Optional branch rename in the tied worktree rename dialog in [#2118](https://github.com/agent-of-empires/agent-of-empires/pull/2118) by [@njbrake](https://github.com/njbrake) ([`3508830`](https://github.com/agent-of-empires/agent-of-empires/commit/3508830312af862b2e2c0b62f897c51c81c0f60c))
- **sandbox:** Host-side before_start hooks that inject env into the container in [#2114](https://github.com/agent-of-empires/agent-of-empires/pull/2114) by [@njbrake](https://github.com/njbrake) ([`9624744`](https://github.com/agent-of-empires/agent-of-empires/commit/962474444e60245be48913d90e94559c6a8a7c5d))
- **sandbox:** Per-session input + repo slug for before_start hooks in [#2121](https://github.com/agent-of-empires/agent-of-empires/pull/2121) by [@njbrake](https://github.com/njbrake) ([`e0daa74`](https://github.com/agent-of-empires/agent-of-empires/commit/e0daa74efafded8371b9268bbd49607243986f92))
- **sandbox:** Per-session input + repo slug for before_start hooks (re-land #2121) in [#2149](https://github.com/agent-of-empires/agent-of-empires/pull/2149) by [@njbrake](https://github.com/njbrake) ([`4dfb0eb`](https://github.com/agent-of-empires/agent-of-empires/commit/4dfb0ebcb364ca0503549257c2bea7192b001294))
- **telemetry:** Wire the session-create counter into the TUI surface in [#2122](https://github.com/agent-of-empires/agent-of-empires/pull/2122) ([`31eb255`](https://github.com/agent-of-empires/agent-of-empires/commit/31eb255e9bfbb669226d6422cd8b5cafd22e1da3))
- **structured-view:** Recall and edit queued prompts with ArrowUp/ArrowDown in [#2155](https://github.com/agent-of-empires/agent-of-empires/pull/2155) by [@Seluj78](https://github.com/Seluj78) ([`e7ce7be`](https://github.com/agent-of-empires/agent-of-empires/commit/e7ce7be64448b4700ace64c85dac494068965560))
- Add "New Session" to the session right-click menu (TUI and web) in [#2195](https://github.com/agent-of-empires/agent-of-empires/pull/2195) by [@Seluj78](https://github.com/Seluj78) ([`f24b469`](https://github.com/agent-of-empires/agent-of-empires/commit/f24b469521a52636483cbcc9960cd6c1d3fdde61))
- **serve:** Notify on AskUserQuestion with a dedicated push and chime in [#2158](https://github.com/agent-of-empires/agent-of-empires/pull/2158) by [@Seluj78](https://github.com/Seluj78) ([`af7b090`](https://github.com/agent-of-empires/agent-of-empires/commit/af7b0906a58aec049dd31e645db8c2a7b86711e7))
- **web:** Render structured-view history recent-first with Load earlier in [#2161](https://github.com/agent-of-empires/agent-of-empires/pull/2161) by [@Seluj78](https://github.com/Seluj78) ([`4ddd738`](https://github.com/agent-of-empires/agent-of-empires/commit/4ddd73845e116be19405d0531cb26c31368efcb2))
- **web:** Dedicated tool cards for ToolSearch, Monitor, TaskStop in [#2167](https://github.com/agent-of-empires/agent-of-empires/pull/2167) by [@Seluj78](https://github.com/Seluj78) ([`afc6eb9`](https://github.com/agent-of-empires/agent-of-empires/commit/afc6eb92d0f76ee7bb64b982b9671a5aad04238a))
- **web:** Pin a project so it persists in the sidebar without sessions in [#2193](https://github.com/agent-of-empires/agent-of-empires/pull/2193) by [@Seluj78](https://github.com/Seluj78) ([`5b696ad`](https://github.com/agent-of-empires/agent-of-empires/commit/5b696ad6b3d445246a370c05df743d314ce38f6c))
- **web:** Show saved projects in new-session wizard Recent tab in [#2166](https://github.com/agent-of-empires/agent-of-empires/pull/2166) by [@Seluj78](https://github.com/Seluj78) ([`92d9a30`](https://github.com/agent-of-empires/agent-of-empires/commit/92d9a30142d8f848d5609fd7729536dc70d418da))
- Allow registering non-git directories as projects in [#2182](https://github.com/agent-of-empires/agent-of-empires/pull/2182) by [@plainlystated](https://github.com/plainlystated) ([`039de77`](https://github.com/agent-of-empires/agent-of-empires/commit/039de7762d4b94a19cb279bf119a25533f91c1b3))
- **web:** Move Profiles into a Settings tab, drop the sidebar button in [#2218](https://github.com/agent-of-empires/agent-of-empires/pull/2218) by [@Seluj78](https://github.com/Seluj78) ([`432e6f4`](https://github.com/agent-of-empires/agent-of-empires/commit/432e6f4a60e37235d7e5c4c95ce2658dc32ba117))
- **serve:** Single live size-owner across TUI, web, and mobile in [#2115](https://github.com/agent-of-empires/agent-of-empires/pull/2115) by [@njbrake](https://github.com/njbrake) ([`d349b6f`](https://github.com/agent-of-empires/agent-of-empires/commit/d349b6f1e57ae3aaa6779559eeb72d2483fbc19f))
- **web:** Surface individual settings in the command palette in [#2197](https://github.com/agent-of-empires/agent-of-empires/pull/2197) by [@Seluj78](https://github.com/Seluj78) ([`2be8a05`](https://github.com/agent-of-empires/agent-of-empires/commit/2be8a059ca88df4779ac58a68fa0a59cfcc09e87))
- **serve:** Web UI to install or update a missing or out-of-date ACP agent in [#2198](https://github.com/agent-of-empires/agent-of-empires/pull/2198) by [@Seluj78](https://github.com/Seluj78) ([`a06be42`](https://github.com/agent-of-empires/agent-of-empires/commit/a06be42f1879bf871be308fd73fdec833d158512))
- **web:** Restore last session on PWA relaunch in [#2200](https://github.com/agent-of-empires/agent-of-empires/pull/2200) by [@Seluj78](https://github.com/Seluj78) ([`592d39b`](https://github.com/agent-of-empires/agent-of-empires/commit/592d39b5c2af2803d15f311206f3da397a5392db))
- **serve:** Smart-rename structured view sessions from the first message in [#2201](https://github.com/agent-of-empires/agent-of-empires/pull/2201) by [@Seluj78](https://github.com/Seluj78) ([`7cacf57`](https://github.com/agent-of-empires/agent-of-empires/commit/7cacf572bba8248b5cd96cd256702a48387c0a9a))
- **settings:** Full-text settings search on the web, fuzzy matching on both surfaces in [#2223](https://github.com/agent-of-empires/agent-of-empires/pull/2223) by [@Seluj78](https://github.com/Seluj78) ([`313c869`](https://github.com/agent-of-empires/agent-of-empires/commit/313c869d03f0f844fd31ad20c9fe16ab98a6a893))
- **cli:** Add aoe killall panic command to force-stop daemon, workers, and tmux sessions in [#2156](https://github.com/agent-of-empires/agent-of-empires/pull/2156) by [@Seluj78](https://github.com/Seluj78) ([`269d4ff`](https://github.com/agent-of-empires/agent-of-empires/commit/269d4ffc509fd54ec61081de4ae2eb8acbd86dc2))
- **web:** Rework sidebar project rows, drop grab bar, hover-swap icon/chevron, add session count in [#2216](https://github.com/agent-of-empires/agent-of-empires/pull/2216) by [@Seluj78](https://github.com/Seluj78) ([`20e8b17`](https://github.com/agent-of-empires/agent-of-empires/commit/20e8b176e36dc48ae6258f73e238880f13ac7338))
- **acp:** Show answered AskUserQuestion in the structured-view transcript in [#2228](https://github.com/agent-of-empires/agent-of-empires/pull/2228) by [@Seluj78](https://github.com/Seluj78) ([`b260a90`](https://github.com/agent-of-empires/agent-of-empires/commit/b260a90fbd4e8add408256060ec2e68ce6f5c2fa))
- **web:** Tap anywhere to open the keyboard on mobile (terminal and structured view) in [#2249](https://github.com/agent-of-empires/agent-of-empires/pull/2249) by [@Seluj78](https://github.com/Seluj78) ([`5b2dec3`](https://github.com/agent-of-empires/agent-of-empires/commit/5b2dec322cd65f12d9453c0ed34ec78f403e98de))
- **web:** Rework new-session wizard into a single smart screen with progressive disclosure in [#2247](https://github.com/agent-of-empires/agent-of-empires/pull/2247) by [@Seluj78](https://github.com/Seluj78) ([`fd5d0f1`](https://github.com/agent-of-empires/agent-of-empires/commit/fd5d0f1c1f1b0075f760f51777d05d1fabd892b5))
- **web:** Recent-first structured-view history with auto-load on scroll-up in [#2240](https://github.com/agent-of-empires/agent-of-empires/pull/2240) by [@Seluj78](https://github.com/Seluj78) ([`d40b122`](https://github.com/agent-of-empires/agent-of-empires/commit/d40b122d327917820bf7e9025c866a9549ea68f7))
- **web:** Move the projects page into a dedicated sidebar section in [#2226](https://github.com/agent-of-empires/agent-of-empires/pull/2226) by [@Seluj78](https://github.com/Seluj78) ([`e946d39`](https://github.com/agent-of-empires/agent-of-empires/commit/e946d39ae17478ec08fd44705fa4cda9f6ee7e2e))


### Other

- Revert "feat(sandbox): per-session input + repo slug for before_start hooks (#2121)" in [#2148](https://github.com/agent-of-empires/agent-of-empires/pull/2148) by [@njbrake](https://github.com/njbrake) ([`0ef30a4`](https://github.com/agent-of-empires/agent-of-empires/commit/0ef30a4d803403a35843629ed980e784e6299c90))
- Update Dependabot labels from 'area:acp' to 'area:web' in [#2136](https://github.com/agent-of-empires/agent-of-empires/pull/2136) by [@Seluj78](https://github.com/Seluj78) ([`91100ad`](https://github.com/agent-of-empires/agent-of-empires/commit/91100adec34bef9225f1093bfde7d658d7ec5233))


### Reverts

- **nix:** Drop rust-overlay pin, fix cfg_select via nixpkgs lock bump in [#2192](https://github.com/agent-of-empires/agent-of-empires/pull/2192) by [@njbrake](https://github.com/njbrake) ([`5e8d69f`](https://github.com/agent-of-empires/agent-of-empires/commit/5e8d69fd9127654cc1342c6313fbed07f0c6c0fd))



### New Contributors

- [@MTGVim](https://github.com/MTGVim) made their first contribution in [#2254](https://github.com/agent-of-empires/agent-of-empires/pull/2254)
- [@plainlystated](https://github.com/plainlystated) made their first contribution in [#2182](https://github.com/agent-of-empires/agent-of-empires/pull/2182)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.11.0...v1.11.1
## [1.11.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.11.0) - 2026-06-10



### Bug Fixes

- On create hooks in container in [#1990](https://github.com/agent-of-empires/agent-of-empires/pull/1990) by [@Davicittod](https://github.com/Davicittod) ([`10827e7`](https://github.com/agent-of-empires/agent-of-empires/commit/10827e79f0facbd1f3cf76d52894c0f42b7dc10f))
- **tui:** Show a cursor in the live-send preview in [#2028](https://github.com/agent-of-empires/agent-of-empires/pull/2028) by [@njbrake](https://github.com/njbrake) ([`d0867e5`](https://github.com/agent-of-empires/agent-of-empires/commit/d0867e55e3fdb8af6df38d90f2b5ed55c3e2540c))
- **tui:** Calmer session archiving and right-click archive in [#2025](https://github.com/agent-of-empires/agent-of-empires/pull/2025) by [@njbrake](https://github.com/njbrake) ([`8ae2770`](https://github.com/agent-of-empires/agent-of-empires/commit/8ae27702421cb7ad4f5b5977ce6271320b6d74ef))
- **session:** Keep wrapped-agent idle status instead of masking to Unknown in [#2030](https://github.com/agent-of-empires/agent-of-empires/pull/2030) by [@njbrake](https://github.com/njbrake) ([`ce6d11c`](https://github.com/agent-of-empires/agent-of-empires/commit/ce6d11cdc2c91381c71350cd1c43ce768a1438cd))
- **tui:** Surface on_create hook output in creation failure dialog in [#1992](https://github.com/agent-of-empires/agent-of-empires/pull/1992) ([`e624006`](https://github.com/agent-of-empires/agent-of-empires/commit/e6240067bb85d227d2b658c9ab8eaf0dc5d6f42f))
- **theme:** Make the theme a single global preference in [#2031](https://github.com/agent-of-empires/agent-of-empires/pull/2031) by [@njbrake](https://github.com/njbrake) ([`72cdb9d`](https://github.com/agent-of-empires/agent-of-empires/commit/72cdb9dd1a95e7477b5801328622a19a417a8508))
- **tui:** Drop phantom project header when only archived sessions remain in [#2033](https://github.com/agent-of-empires/agent-of-empires/pull/2033) by [@njbrake](https://github.com/njbrake) ([`73f9677`](https://github.com/agent-of-empires/agent-of-empires/commit/73f96778cc4b4fb207e311cd14517518134052d0))
- **test:** Gate harness helpers behind serve feature in [#2034](https://github.com/agent-of-empires/agent-of-empires/pull/2034) by [@jerome-benoit](https://github.com/jerome-benoit) ([`a77c61a`](https://github.com/agent-of-empires/agent-of-empires/commit/a77c61a416d827968881b355b9cc04fdc28ac0ad))
- **web:** Keep in-progress profile description edit across the async load by [@njbrake](https://github.com/njbrake) ([`6152cf6`](https://github.com/agent-of-empires/agent-of-empires/commit/6152cf66431401ea8eab282151ffd38bdd544f7b))
- **sandbox:** Skip glob-like volume_ignores entries instead of mounting them literally in [#2037](https://github.com/agent-of-empires/agent-of-empires/pull/2037) by [@njbrake](https://github.com/njbrake) ([`556175c`](https://github.com/agent-of-empires/agent-of-empires/commit/556175c46ddfe5bd1c40ed92279a9173b4eeff8c))
- **hooks:** Honor agent config-dir env vars when installing status hooks in [#2038](https://github.com/agent-of-empires/agent-of-empires/pull/2038) by [@uzi](https://github.com/uzi) ([`21983cd`](https://github.com/agent-of-empires/agent-of-empires/commit/21983cd00b7f9e6f773c703bf28c779bd8bcfde1))
- **web:** Drop orphaned split-diff files left over from #1969 rewrite by [@njbrake](https://github.com/njbrake) ([`a0c4dc1`](https://github.com/agent-of-empires/agent-of-empires/commit/a0c4dc1a5a3d324ddd583fd33e749e3e9d7058b2))
- **lint:** Remove frontend ESLint warnings and max-warnings allowance in [#2040](https://github.com/agent-of-empires/agent-of-empires/pull/2040) by [@Eric162](https://github.com/Eric162) ([`0e26acd`](https://github.com/agent-of-empires/agent-of-empires/commit/0e26acd48f441ec12e908f3cb3f39c33b18fc4d0))
- **hooks:** Ignore empty CODEX_HOME when resolving codex config path in [#2043](https://github.com/agent-of-empires/agent-of-empires/pull/2043) by [@uzi](https://github.com/uzi) ([`4918208`](https://github.com/agent-of-empires/agent-of-empires/commit/49182086e3a6ddefcaa6b762019dd947a69e891b))
- **build:** Resolve git HEAD/index via rev-parse so worktree builds cache in [#2050](https://github.com/agent-of-empires/agent-of-empires/pull/2050) by [@njbrake](https://github.com/njbrake) ([`5717203`](https://github.com/agent-of-empires/agent-of-empires/commit/571720355de5a2523fa00af1fe592f666796f46b))
- **tui:** Exit live mode when a select-only click moves to another session in [#2057](https://github.com/agent-of-empires/agent-of-empires/pull/2057) by [@njbrake](https://github.com/njbrake) ([`fe1b776`](https://github.com/agent-of-empires/agent-of-empires/commit/fe1b776437278a7ba2059c5f64b361d2011b1930))
- **acp:** Re-adopt live orphan runners so a failed handshake self-heals in [#2053](https://github.com/agent-of-empires/agent-of-empires/pull/2053) by [@njbrake](https://github.com/njbrake) ([`3e14345`](https://github.com/agent-of-empires/agent-of-empires/commit/3e14345944d56450b3908adba9462cb29c167420))
- **server:** Drop stale last_error on healthy instance after recovery in [#2060](https://github.com/agent-of-empires/agent-of-empires/pull/2060) by [@njbrake](https://github.com/njbrake) ([`5f6a052`](https://github.com/agent-of-empires/agent-of-empires/commit/5f6a052aa7489a8ddf2da79e762279e20ba25e8d))
- **tui:** Unpin a project from every scope so empty headers clear in [#2059](https://github.com/agent-of-empires/agent-of-empires/pull/2059) by [@njbrake](https://github.com/njbrake) ([`f2663ab`](https://github.com/agent-of-empires/agent-of-empires/commit/f2663abcc2cda9dfaa093336bf1d1d25e320088d))
- **server:** Refresh recovery suppression marks so queued candidates don't age out in [#2061](https://github.com/agent-of-empires/agent-of-empires/pull/2061) by [@njbrake](https://github.com/njbrake) ([`a08ed77`](https://github.com/agent-of-empires/agent-of-empires/commit/a08ed776524c229c217112fc4e778e645738e5c6))
- **tui:** Boot live-send agent pane at the visible size to kill the resize race in [#2064](https://github.com/agent-of-empires/agent-of-empires/pull/2064) by [@njbrake](https://github.com/njbrake) ([`178be86`](https://github.com/agent-of-empires/agent-of-empires/commit/178be86871839f5901251fab992b76ec1fd68b0c))
- **web:** Run on_create hooks for sessions created via the web API in [#2069](https://github.com/agent-of-empires/agent-of-empires/pull/2069) by [@njbrake](https://github.com/njbrake) ([`ced38b8`](https://github.com/agent-of-empires/agent-of-empires/commit/ced38b8d20d6941173fd566a56e65cb00110376f))
- **tui:** Keep the pull-image banner from clobbering itself mid-pull in [#2073](https://github.com/agent-of-empires/agent-of-empires/pull/2073) by [@njbrake](https://github.com/njbrake) ([`5f372fd`](https://github.com/agent-of-empires/agent-of-empires/commit/5f372fde38939c67a7a86011fdc6b0d6a24639d4))
- **theme:** Align theme color projection in [#2074](https://github.com/agent-of-empires/agent-of-empires/pull/2074) by [@jerome-benoit](https://github.com/jerome-benoit) ([`42e051d`](https://github.com/agent-of-empires/agent-of-empires/commit/42e051d32b0a17fb470947c38096b1270ae16eb9))
- **tui:** Resolve empty project-header pin state by label so stale pins can be cleared in [#2076](https://github.com/agent-of-empires/agent-of-empires/pull/2076) by [@njbrake](https://github.com/njbrake) ([`4e76d89`](https://github.com/agent-of-empires/agent-of-empires/commit/4e76d89ba56fc6d7a0a41a2a3ff4ab8aa7f4d9ab))
- **theme:** Centralize projected dashboard colors in [#2080](https://github.com/agent-of-empires/agent-of-empires/pull/2080) by [@jerome-benoit](https://github.com/jerome-benoit) ([`f253b4e`](https://github.com/agent-of-empires/agent-of-empires/commit/f253b4e4315ee6414b9e5c8af1aed4826695cc1c))
- **tui:** Move settings status into the footer with auto-dismiss in [#2084](https://github.com/agent-of-empires/agent-of-empires/pull/2084) by [@njbrake](https://github.com/njbrake) ([`970bc38`](https://github.com/agent-of-empires/agent-of-empires/commit/970bc38bc0540d00a70b46f39c60a87f8c39156e))
- **web:** Keep the agent prompt visible under the mobile keyboard and keep streaming while reading scrollback in [#2087](https://github.com/agent-of-empires/agent-of-empires/pull/2087) by [@njbrake](https://github.com/njbrake) ([`fb9306b`](https://github.com/agent-of-empires/agent-of-empires/commit/fb9306be253aaa16a0f90f0c99a07de746ef8928))


### Features

- **acp:** Forward agent-native MCP config via live read-through, merged under global in [#1998](https://github.com/agent-of-empires/agent-of-empires/pull/1998) by [@Seluj78](https://github.com/Seluj78) ([`a6348f0`](https://github.com/agent-of-empires/agent-of-empires/commit/a6348f03f85cefc91c025a10db9370721f3628ed))
- **serve:** Persist web login sessions across daemon restart, fix devices page in [#1999](https://github.com/agent-of-empires/agent-of-empires/pull/1999) by [@Seluj78](https://github.com/Seluj78) ([`de5bf9f`](https://github.com/agent-of-empires/agent-of-empires/commit/de5bf9fde33bc96998dba8d4d727a17caf0421bb))
- **build:** Share dependency builds across worktrees via kache in [#2000](https://github.com/agent-of-empires/agent-of-empires/pull/2000) by [@Seluj78](https://github.com/Seluj78) ([`dcaa28c`](https://github.com/agent-of-empires/agent-of-empires/commit/dcaa28cdec4bcfdf4be1fccd3968fd0bac2df190))
- **tui:** Anchor preview selection to scrollback so it spans pages in [#1980](https://github.com/agent-of-empires/agent-of-empires/pull/1980) by [@njbrake](https://github.com/njbrake) ([`d178d06`](https://github.com/agent-of-empires/agent-of-empires/commit/d178d06b126e2deb15d3a11ab521b7e4d3ec31bd))
- **acp:** Per-profile and trusted project-local MCP config layers in [#2001](https://github.com/agent-of-empires/agent-of-empires/pull/2001) by [@Seluj78](https://github.com/Seluj78) ([`a62895a`](https://github.com/agent-of-empires/agent-of-empires/commit/a62895a8de06b39df4f3730fe9b7b9f2bdf78c74))
- **diff:** Render diffs with @pierre/diffs (virtualized, worker-pool highlighting, in-diff find) in [#1969](https://github.com/agent-of-empires/agent-of-empires/pull/1969) by [@Eric162](https://github.com/Eric162) ([`1353293`](https://github.com/agent-of-empires/agent-of-empires/commit/13532939f7e0802a6aa4a9ba7faaedc0165db5dd))
- **worktree:** Tie session title and worktree directory name together in [#1997](https://github.com/agent-of-empires/agent-of-empires/pull/1997) by [@Seluj78](https://github.com/Seluj78) ([`51fe1bd`](https://github.com/agent-of-empires/agent-of-empires/commit/51fe1bd9b8413707f5f2225cc7f6752bb740df57))
- **mcp:** Unified MCP management surface (read model, conflict, keep-on-removal, CLI, web) in [#2006](https://github.com/agent-of-empires/agent-of-empires/pull/2006) by [@Seluj78](https://github.com/Seluj78) ([`f4d7d74`](https://github.com/agent-of-empires/agent-of-empires/commit/f4d7d7411bd594b82e8e75e6013ef0feee77a8eb))
- **file-watch:** Server consumer migration; AppState event-driven storage mirror in [#1739](https://github.com/agent-of-empires/agent-of-empires/pull/1739) by [@jerome-benoit](https://github.com/jerome-benoit) ([`d0bf6b0`](https://github.com/agent-of-empires/agent-of-empires/commit/d0bf6b039fc692c1171e155a5cda403e851b44f3))
- **file-watch:** TUI HomeView event-driven storage reload in [#1740](https://github.com/agent-of-empires/agent-of-empires/pull/1740) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9af7f59`](https://github.com/agent-of-empires/agent-of-empires/commit/9af7f59184ab8ec3674a22d7a3e3c162d2e8d15b))
- **tui:** Configure command override + extra args in the restart dialog in [#2041](https://github.com/agent-of-empires/agent-of-empires/pull/2041) by [@Eric162](https://github.com/Eric162) ([`b19c2b1`](https://github.com/agent-of-empires/agent-of-empires/commit/b19c2b18ebf338c40665b4be652a4eb9514d36cb))
- **web:** Single-source profile-settings write allowlist from the schema in [#2049](https://github.com/agent-of-empires/agent-of-empires/pull/2049) by [@njbrake](https://github.com/njbrake) ([`a700fb1`](https://github.com/agent-of-empires/agent-of-empires/commit/a700fb1a773d2908443385b6ac5622d5ae7b5c82))
- **tui:** Add "New Session" to the project/group right-click menu in [#2051](https://github.com/agent-of-empires/agent-of-empires/pull/2051) by [@njbrake](https://github.com/njbrake) ([`467aa89`](https://github.com/agent-of-empires/agent-of-empires/commit/467aa89c6f23adcce8804efc27da0d01ff27c939))
- **sandbox:** Expand glob volume_ignores at create time with a confirm gate in [#2054](https://github.com/agent-of-empires/agent-of-empires/pull/2054) by [@njbrake](https://github.com/njbrake) ([`92b1710`](https://github.com/agent-of-empires/agent-of-empires/commit/92b17109ec3e6afb0d2b7557b7b465c45114fcff))
- **tui:** Pin a project so it persists without sessions in [#2055](https://github.com/agent-of-empires/agent-of-empires/pull/2055) by [@njbrake](https://github.com/njbrake) ([`d3784a0`](https://github.com/agent-of-empires/agent-of-empires/commit/d3784a09d3ea0018f5c668dc2995f01de8d23b92))
- **archive:** Archive an entire project at once in [#2052](https://github.com/agent-of-empires/agent-of-empires/pull/2052) by [@njbrake](https://github.com/njbrake) ([`83cab6d`](https://github.com/agent-of-empires/agent-of-empires/commit/83cab6d267cb6969dc995cc03267e22b1042053b))
- **tui:** Add Snooze to the session right-click context menu in [#2058](https://github.com/agent-of-empires/agent-of-empires/pull/2058) by [@njbrake](https://github.com/njbrake) ([`2018c2b`](https://github.com/agent-of-empires/agent-of-empires/commit/2018c2b0b051d3502449e53b3d5e90f190d7150f))
- **tui:** Offer to pull a newer sandbox image when one is available in [#2065](https://github.com/agent-of-empires/agent-of-empires/pull/2065) by [@njbrake](https://github.com/njbrake) ([`3541740`](https://github.com/agent-of-empires/agent-of-empires/commit/35417408ab558667880ad279d1b9cf14f0ea6b82))
- **acp:** Bump claude-agent-acp floor to 0.44.0 in [#2077](https://github.com/agent-of-empires/agent-of-empires/pull/2077) by [@Seluj78](https://github.com/Seluj78) ([`39e2a95`](https://github.com/agent-of-empires/agent-of-empires/commit/39e2a953ddeabdc19078149cef487b7d6fe5060b))
- **web:** Stale-PWA update banner, cache headers, and ETag revalidation in [#2079](https://github.com/agent-of-empires/agent-of-empires/pull/2079) by [@njbrake](https://github.com/njbrake) ([`b9ab75d`](https://github.com/agent-of-empires/agent-of-empires/commit/b9ab75d5373737dcf8abbf2f027689ce8b714d36))
- Add bare repository clone option to web dashboard in [#2081](https://github.com/agent-of-empires/agent-of-empires/pull/2081) by [@flpdorea](https://github.com/flpdorea) ([`0b52207`](https://github.com/agent-of-empires/agent-of-empires/commit/0b52207e18416ded34b56ded3cfe1b8f517e55ed))
- **web:** Mobile terminals adopt the TUI's live-mode architecture (capture streaming, native scroll, no PTY) in [#2085](https://github.com/agent-of-empires/agent-of-empires/pull/2085) by [@njbrake](https://github.com/njbrake) ([`21be4f2`](https://github.com/agent-of-empires/agent-of-empires/commit/21be4f2427cdac5b917bb8c7d5555d6900d93bcb))


### Other

- Enforce prettier in CI by [@Eric162](https://github.com/Eric162) ([`12f4afc`](https://github.com/agent-of-empires/agent-of-empires/commit/12f4afcda5c406d06ca374fd0ce92990debc7f2f))
- Merge pull request #1993 from Eric162/format-web-phase-2-3 in [#1993](https://github.com/agent-of-empires/agent-of-empires/pull/1993) by [@njbrake](https://github.com/njbrake) ([`d81f654`](https://github.com/agent-of-empires/agent-of-empires/commit/d81f654ae238b7951c3791fa708c44be0ea6bc3d))
- Merge pull request #2032 from agent-of-empires/fix/profiles-live-test-flake in [#2032](https://github.com/agent-of-empires/agent-of-empires/pull/2032) by [@njbrake](https://github.com/njbrake) ([`8ac04e4`](https://github.com/agent-of-empires/agent-of-empires/commit/8ac04e43a620cd3d32515be9faad8d61ccb79a53))
- Merge pull request #2024 from Eric162/format-web-phase-4 in [#2024](https://github.com/agent-of-empires/agent-of-empires/pull/2024) by [@njbrake](https://github.com/njbrake) ([`24232ec`](https://github.com/agent-of-empires/agent-of-empires/commit/24232ec8421f3147430fba4d9fec4be6db1d3d3d))


### Performance

- **diff:** Cache contents + dedupe server scan to kill diff-switch lag in [#2042](https://github.com/agent-of-empires/agent-of-empires/pull/2042) by [@Eric162](https://github.com/Eric162) ([`6d604ad`](https://github.com/agent-of-empires/agent-of-empires/commit/6d604ad95c1533df2db21c4f0de0cb8c33b9b2b6))



### New Contributors

- [@blacksmith-sh[bot]](https://github.com/blacksmith-sh[bot]) made their first contribution in [#2063](https://github.com/agent-of-empires/agent-of-empires/pull/2063)
- [@uzi](https://github.com/uzi) made their first contribution in [#2043](https://github.com/agent-of-empires/agent-of-empires/pull/2043)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.10.1...v1.11.0
## [1.10.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.10.1) - 2026-06-05



### Bug Fixes

- Preserve inherited sandbox env resolution in [#1919](https://github.com/agent-of-empires/agent-of-empires/pull/1919) by [@njbrake](https://github.com/njbrake) ([`5e146f2`](https://github.com/agent-of-empires/agent-of-empires/commit/5e146f2aff260f2afc90da0fe8ba6c87343aeb2b))
- **cockpit:** Open transcript markdown links in a new tab by [@Seluj78](https://github.com/Seluj78) ([`47f2ef1`](https://github.com/agent-of-empires/agent-of-empires/commit/47f2ef1b687334f627759dcf4b0d256b70dd56f7))
- **cockpit:** Keep mobile composer footer actions reachable on narrow viewports by [@Seluj78](https://github.com/Seluj78) ([`d7d814e`](https://github.com/agent-of-empires/agent-of-empires/commit/d7d814eed61aa01033bafe029d25ff74250d84ae))
- **cockpit:** Clamp inlined tool label in working spinner by [@Seluj78](https://github.com/Seluj78) ([`b15e86f`](https://github.com/agent-of-empires/agent-of-empires/commit/b15e86f95b9b41ead24ad3d1d118b148a0748b59))
- **cockpit:** Show file path and structured diffs on Codex edit cards by [@Seluj78](https://github.com/Seluj78) ([`b9cba1f`](https://github.com/agent-of-empires/agent-of-empires/commit/b9cba1fffd685ad17769c0e7b00d397e3f2929ca))
- **cockpit:** Gemini permissioned tools, fix null args and missing tool cards by [@Seluj78](https://github.com/Seluj78) ([`ecd0b80`](https://github.com/agent-of-empires/agent-of-empires/commit/ecd0b802ccc8c0ef30dab3cce22416ca4b32436b))
- **web:** Add sidebar separator borders and align the sort tooltip style by [@Seluj78](https://github.com/Seluj78) ([`b1ccb50`](https://github.com/agent-of-empires/agent-of-empires/commit/b1ccb504214657cdfe7b40ac9fc4ef5a38e76094))
- **web:** Dedupe new-session wizard Recent projects on trailing slash by [@Seluj78](https://github.com/Seluj78) ([`0633956`](https://github.com/agent-of-empires/agent-of-empires/commit/0633956676d3fc01c7f9f66e83432cbc84e7c3e0))
- **cockpit:** Queue image attachments instead of dropping them mid-turn by [@Seluj78](https://github.com/Seluj78) ([`745bd6d`](https://github.com/agent-of-empires/agent-of-empires/commit/745bd6d1a379435c17561efc3bee743b6429089a))
- **web:** Stop diff comments writing empty localStorage keys and sweep orphans by [@Seluj78](https://github.com/Seluj78) ([`61b1911`](https://github.com/agent-of-empires/agent-of-empires/commit/61b19111f14a7cfcc0ef17d3dd7e1d8c0adbad79))
- **cockpit:** Recover end-of-turn wedge on background work and explain cockpit cancel by [@Seluj78](https://github.com/Seluj78) ([`c48d3f4`](https://github.com/agent-of-empires/agent-of-empires/commit/c48d3f4bb70abbf0549226fd27b8658c70d6e0cd))
- **test:** Unwrap hook_status_dir Result in urgent-flag test by [@Seluj78](https://github.com/Seluj78) ([`55bcb1f`](https://github.com/agent-of-empires/agent-of-empires/commit/55bcb1f019e23ff05a82881575381d14a6da4400))
- **session:** Upsert into the live registry on create to avoid duplicate ids by [@Seluj78](https://github.com/Seluj78) ([`f45bf4e`](https://github.com/agent-of-empires/agent-of-empires/commit/f45bf4e7030c1105368e900e2470702a1cdd2147))
- **cockpit:** Skip session/set_mode for modes the agent has not advertised by [@Seluj78](https://github.com/Seluj78) ([`9192539`](https://github.com/agent-of-empires/agent-of-empires/commit/9192539cc85216955778eabac09058224ba7ff7d))
- **cockpit:** Respect agent_command_override in aoe add --cmd gates by [@Seluj78](https://github.com/Seluj78) ([`071be17`](https://github.com/agent-of-empires/agent-of-empires/commit/071be17be98ee576280fd50a609ae229c80b3ec1))
- **cockpit:** Render opencode todo updates by [@Seluj78](https://github.com/Seluj78) ([`f1b04a9`](https://github.com/agent-of-empires/agent-of-empires/commit/f1b04a9313a550bb6d8de9cad96590726304fedb))
- **settings:** Mark cockpit_defaults #[setting(skip)] for the derived schema in [#1866](https://github.com/agent-of-empires/agent-of-empires/pull/1866) by [@Seluj78](https://github.com/Seluj78) ([`6b8d52e`](https://github.com/agent-of-empires/agent-of-empires/commit/6b8d52eac11146858ae46e31706a9074aa651ef4))
- **telemetry:** Robustness cleanups (RMW lock, single config load, throttle comment, interval jitter) in [#1938](https://github.com/agent-of-empires/agent-of-empires/pull/1938) by [@Seluj78](https://github.com/Seluj78) ([`74f61bf`](https://github.com/agent-of-empires/agent-of-empires/commit/74f61bf390e2f6e108420c5c88949266b992581b))
- **tui:** Forward typed semicolons in live mode in [#1949](https://github.com/agent-of-empires/agent-of-empires/pull/1949) by [@njbrake](https://github.com/njbrake) ([`9976535`](https://github.com/agent-of-empires/agent-of-empires/commit/997653575a26f0155df23f431738f28e1ce3e71f))
- **website:** Rebuild guides landing page and consolidate YouTube embed in [#1956](https://github.com/agent-of-empires/agent-of-empires/pull/1956) by [@njbrake](https://github.com/njbrake) ([`4b19740`](https://github.com/agent-of-empires/agent-of-empires/commit/4b19740b853ca2ef25687e9ed786044a7f3df68a))
- **tmux:** Lower paste-buffer threshold so short pastes use bracketed paste in [#1947](https://github.com/agent-of-empires/agent-of-empires/pull/1947) by [@BTForIT](https://github.com/BTForIT) ([`f75f9a7`](https://github.com/agent-of-empires/agent-of-empires/commit/f75f9a79ed079114d5bf3c4f80055233e8722139))
- **tui:** Peel trailing Enter off paste burst so Submit still fires in [#1944](https://github.com/agent-of-empires/agent-of-empires/pull/1944) by [@BTForIT](https://github.com/BTForIT) ([`6cb2bcc`](https://github.com/agent-of-empires/agent-of-empires/commit/6cb2bccf756abac459d35d45141ba6958dcd8dda))
- **tui:** Let 'j'/'k' reach list picker filters instead of navigating in [#1964](https://github.com/agent-of-empires/agent-of-empires/pull/1964) ([`07e93fd`](https://github.com/agent-of-empires/agent-of-empires/commit/07e93fdbbf41c920da705d71b9de7c1360987782))
- **logging:** Silence no-op filter swaps to break file-watch OOM loop in [#1958](https://github.com/agent-of-empires/agent-of-empires/pull/1958) by [@Seluj78](https://github.com/Seluj78) ([`2cc67d8`](https://github.com/agent-of-empires/agent-of-empires/commit/2cc67d887c3777afbd00262f2b35dc34473fd5b0))
- **cockpit:** Bound the reconciler respawn loop and surface fast worker crashes in [#1955](https://github.com/agent-of-empires/agent-of-empires/pull/1955) by [@Seluj78](https://github.com/Seluj78) ([`ae20a33`](https://github.com/agent-of-empires/agent-of-empires/commit/ae20a3302d991fef9643a021dc69bc5f464dcf75))
- **cockpit:** Self-terminate orphaned runners so dead-daemon agents stop leaking in [#1922](https://github.com/agent-of-empires/agent-of-empires/pull/1922) by [@Seluj78](https://github.com/Seluj78) ([`a571db4`](https://github.com/agent-of-empires/agent-of-empires/commit/a571db4ba298dd7cf623d397c69d8e62db4396d0))
- **serve:** Require the default_base_branch key on PATCH /api/projects by [@Seluj78](https://github.com/Seluj78) ([`fabc2ef`](https://github.com/agent-of-empires/agent-of-empires/commit/fabc2eff541b82af71cb27de958aee78312f57ae))
- **web:** Lock project form and row actions while a save is in flight by [@Seluj78](https://github.com/Seluj78) ([`2344fd6`](https://github.com/agent-of-empires/agent-of-empires/commit/2344fd6393b3f53a0dc495d8447f00d4d4edd2af))
- **test:** Use a valid Playwright locator in the projects-edit spec by [@Seluj78](https://github.com/Seluj78) ([`6313d99`](https://github.com/agent-of-empires/agent-of-empires/commit/6313d99ea15243445b244997079f36aac14dfe39))
- **tmux:** Show Waiting when Claude is blocked on an approval prompt (#1913) in [#1981](https://github.com/agent-of-empires/agent-of-empires/pull/1981) by [@njbrake](https://github.com/njbrake) ([`f24d14a`](https://github.com/agent-of-empires/agent-of-empires/commit/f24d14afddfca5a59bee92e770c316e1fcae6571))


### Features

- **web:** Show rate-limited indicator on sidebar session rows by [@Seluj78](https://github.com/Seluj78) ([`fb1d2a1`](https://github.com/agent-of-empires/agent-of-empires/commit/fb1d2a1b206b2061a9b4032f81630d7d87e98b2e))
- **cockpit:** Respawn build-stale cockpit workers after aoe update by [@Seluj78](https://github.com/Seluj78) ([`f210afa`](https://github.com/agent-of-empires/agent-of-empires/commit/f210afa6361a57a46cc2e530b96aad93c31d5a81))
- **cockpit:** Opt-in auto-resume after rate-limit reset by [@Seluj78](https://github.com/Seluj78) ([`d8afe8e`](https://github.com/agent-of-empires/agent-of-empires/commit/d8afe8e9f07327ef40c0509c02cb10743e409749))
- **worktree:** Edit a session's workdir name after creation by [@Seluj78](https://github.com/Seluj78) ([`7886271`](https://github.com/agent-of-empires/agent-of-empires/commit/788627187588102ec4272eab3c9261005f4d4612))
- **web:** Nested repo+group sidebar grouping mode by [@Seluj78](https://github.com/Seluj78) ([`b925377`](https://github.com/agent-of-empires/agent-of-empires/commit/b925377a6421d010bd9f7db41398399d09504891))
- **web:** Edit an existing session's group from the sidebar by [@Seluj78](https://github.com/Seluj78) ([`d81c325`](https://github.com/agent-of-empires/agent-of-empires/commit/d81c3251c519bae62e59ddf92c2b6bd07f4f4a8e))
- **web:** Sidebar multi-select for bulk pin, archive, and snooze by [@Seluj78](https://github.com/Seluj78) ([`9fea4d1`](https://github.com/agent-of-empires/agent-of-empires/commit/9fea4d1fcc6f546aec22e3c17a944f4ec566e369))
- **cockpit:** Open transcript path:line file links in the in-app viewer by [@Seluj78](https://github.com/Seluj78) ([`09109a6`](https://github.com/agent-of-empires/agent-of-empires/commit/09109a60ecca166a75da43f3f83985e9523fa572))
- **web:** Add attention sort mode to the sidebar by [@Seluj78](https://github.com/Seluj78) ([`257a94a`](https://github.com/agent-of-empires/agent-of-empires/commit/257a94ab59593c398163a5eab05c705c50b90e4c))
- **cockpit:** Approval-card command preview and a compact-tools density toggle by [@Seluj78](https://github.com/Seluj78) ([`96fc154`](https://github.com/agent-of-empires/agent-of-empires/commit/96fc1543b0ac7a1091928a9fd975714cbae560d8))
- **serve:** Restart the aoe serve daemon after update by [@Seluj78](https://github.com/Seluj78) ([`13f1ab2`](https://github.com/agent-of-empires/agent-of-empires/commit/13f1ab2cb0ed371f8ed685e5b04bc19ff8866441))
- **cockpit:** Honor agent_command_override on cockpit spawn and preview it in the wizard by [@Seluj78](https://github.com/Seluj78) ([`0bbc4c2`](https://github.com/agent-of-empires/agent-of-empires/commit/0bbc4c2c7c3b354df63ef3d91ecab74dd6d69bb4))
- **web:** Show empty-state hint in sidebar when no sessions by [@Seluj78](https://github.com/Seluj78) ([`3546188`](https://github.com/agent-of-empires/agent-of-empires/commit/354618871653990f78fdd5db9995239ca662a1d2))
- **web:** Pick a theme during first-run onboarding by [@Seluj78](https://github.com/Seluj78) ([`e1eaf1c`](https://github.com/agent-of-empires/agent-of-empires/commit/e1eaf1c407f33a2a84061d7c096f73f04ce0e2df))
- Persist the dashboard first-run tour "seen" flag in the backend by [@Seluj78](https://github.com/Seluj78) ([`6c1364a`](https://github.com/agent-of-empires/agent-of-empires/commit/6c1364a57fecb56619ab4d7789857ac5248f29fa))
- **cockpit:** Add configurable OpenCode defaults by [@Seluj78](https://github.com/Seluj78) ([`6f0cf23`](https://github.com/agent-of-empires/agent-of-empires/commit/6f0cf235aac0c196f57e54e33ccb466f37e9b8d0))
- **cli:** Add --interactive session-name prompt to aoe add by [@Seluj78](https://github.com/Seluj78) ([`1cd329c`](https://github.com/agent-of-empires/agent-of-empires/commit/1cd329c8f1983d02d6d334ce686c27899d4638ad))
- **cockpit:** Show and edit the resolved launch command in the new-session wizard by [@Seluj78](https://github.com/Seluj78) ([`537bfa3`](https://github.com/agent-of-empires/agent-of-empires/commit/537bfa3869779c2e9e7471f4288103281a7a6305))
- **tui:** Focus title field for New from selection in [#1928](https://github.com/agent-of-empires/agent-of-empires/pull/1928) by [@Eric162](https://github.com/Eric162) ([`cd4aaae`](https://github.com/agent-of-empires/agent-of-empires/commit/cd4aaaef199f8fc27efad75a9090b64487088bae))
- **telemetry:** Capture serve deployment mode (auth + exposure) in [#1941](https://github.com/agent-of-empires/agent-of-empires/pull/1941) by [@Seluj78](https://github.com/Seluj78) ([`0fc1962`](https://github.com/agent-of-empires/agent-of-empires/commit/0fc19626f4b1c330126886a26b394b452dbb44e2))
- **telemetry:** Add mutually-exclusive session substrate census in [#1930](https://github.com/agent-of-empires/agent-of-empires/pull/1930) by [@Seluj78](https://github.com/Seluj78) ([`d093f4c`](https://github.com/agent-of-empires/agent-of-empires/commit/d093f4cdbbac15bf30286ab6f8eace90512d2aca))
- **telemetry:** Census of pinned/snoozed/archived sessions in usage_snapshot in [#1931](https://github.com/agent-of-empires/agent-of-empires/pull/1931) by [@Seluj78](https://github.com/Seluj78) ([`65a2fc7`](https://github.com/agent-of-empires/agent-of-empires/commit/65a2fc746f2419df6e569a225941c62622479d56))
- **telemetry:** Replace bespoke seen signals with an allowlisted usage-signal registry in [#1932](https://github.com/agent-of-empires/agent-of-empires/pull/1932) by [@Seluj78](https://github.com/Seluj78) ([`003b069`](https://github.com/agent-of-empires/agent-of-empires/commit/003b0694ca89a4acd3bde25a7cc1030160f48b5d))
- **telemetry:** Track which CLI subcommands run via cli_usage in [#1933](https://github.com/agent-of-empires/agent-of-empires/pull/1933) by [@Seluj78](https://github.com/Seluj78) ([`b8f011e`](https://github.com/agent-of-empires/agent-of-empires/commit/b8f011e0772a42cc4347fd6e75efb7b94e65082a))
- **telemetry:** Report data-schema version and update staleness in [#1934](https://github.com/agent-of-empires/agent-of-empires/pull/1934) by [@Seluj78](https://github.com/Seluj78) ([`3aa42f3`](https://github.com/agent-of-empires/agent-of-empires/commit/3aa42f3f2f9832e5a31988c9984355e473bfedfe))
- **web:** Enforce eslint in CI and add you-might-not-need-an-effect in [#1940](https://github.com/agent-of-empires/agent-of-empires/pull/1940) by [@Eric162](https://github.com/Eric162) ([`1da69d0`](https://github.com/agent-of-empires/agent-of-empires/commit/1da69d0b4e98f492012acad3295ff41f7f65ce48))
- **telemetry:** Per-event uuid idempotency key and model-family upkeep docs in [#1935](https://github.com/agent-of-empires/agent-of-empires/pull/1935) by [@Seluj78](https://github.com/Seluj78) ([`7a79b15`](https://github.com/agent-of-empires/agent-of-empires/commit/7a79b151fce90a9ce12c058fb7b97e9693a42cd2))
- **telemetry:** Capture client form-factor (desktop / mobile / PWA) on the seen ping in [#1936](https://github.com/agent-of-empires/agent-of-empires/pull/1936) by [@Seluj78](https://github.com/Seluj78) ([`91e5bc3`](https://github.com/agent-of-empires/agent-of-empires/commit/91e5bc3eacbedc7d6248887cf27212fef74827ff))
- **telemetry:** Time-aggregated serve usage snapshots (sample 30m, send 4h) in [#1939](https://github.com/agent-of-empires/agent-of-empires/pull/1939) by [@Seluj78](https://github.com/Seluj78) ([`a42d969`](https://github.com/agent-of-empires/agent-of-empires/commit/a42d9695d0c5a4546ff1994c8db1a29fc8357619))
- **telemetry:** Instrument diff/comments/terminal usage signals in [#1946](https://github.com/agent-of-empires/agent-of-empires/pull/1946) by [@Seluj78](https://github.com/Seluj78) ([`b739c4f`](https://github.com/agent-of-empires/agent-of-empires/commit/b739c4f2b504fd2b3e24042c9c2ba9c9e676549f))
- **cockpit:** Telemetry for cockpit interaction depth (approvals, switches, plan mode, queued prompts) in [#1937](https://github.com/agent-of-empires/agent-of-empires/pull/1937) by [@Seluj78](https://github.com/Seluj78) ([`284df22`](https://github.com/agent-of-empires/agent-of-empires/commit/284df2285cf774e034634af9794a6000b6d119d1))
- Add default base branch for new worktrees in [#1943](https://github.com/agent-of-empires/agent-of-empires/pull/1943) by [@njbrake](https://github.com/njbrake) ([`94b1f64`](https://github.com/agent-of-empires/agent-of-empires/commit/94b1f64f66cf76f39e1692f3d507e2606138f05d))
- **acp:** Retire cockpit, make the structured view the web dashboard default in [#1925](https://github.com/agent-of-empires/agent-of-empires/pull/1925) by [@njbrake](https://github.com/njbrake) ([`b9fcbfa`](https://github.com/agent-of-empires/agent-of-empires/commit/b9fcbfae7cfc8a7d0f22fd27ce00d22538f8637f))
- **config:** Support the XDG config path on macOS (opt-in, no forced move) in [#1968](https://github.com/agent-of-empires/agent-of-empires/pull/1968) by [@njbrake](https://github.com/njbrake) ([`83e2a54`](https://github.com/agent-of-empires/agent-of-empires/commit/83e2a5419b4ae428dd041901e56833c73ec44038))
- **worktree:** Honor per-project default base branch for the launch repo by [@Seluj78](https://github.com/Seluj78) ([`79d3a1a`](https://github.com/agent-of-empires/agent-of-empires/commit/79d3a1a4a529eded47adb224e40c4a56457b96bc))
- **serve:** Add PATCH /api/projects/{name} to edit a project's base branch by [@Seluj78](https://github.com/Seluj78) ([`8f6996a`](https://github.com/agent-of-empires/agent-of-empires/commit/8f6996a6b0474b15d62d6041d40a586f783ddbee))
- **web:** Edit a project's default base branch from the Projects view by [@Seluj78](https://github.com/Seluj78) ([`171a235`](https://github.com/agent-of-empires/agent-of-empires/commit/171a2354b631ce0c8eb830139b67c942a1e988cd))
- **web:** Edit projects in a modal with a labeled, explained base-branch field by [@Seluj78](https://github.com/Seluj78) ([`b293fa5`](https://github.com/agent-of-empires/agent-of-empires/commit/b293fa54ef67808dd2f8d8c45ae822ba19a301fc))
- **diff:** Default diff comparison to the worktree base branch in [#1978](https://github.com/agent-of-empires/agent-of-empires/pull/1978) by [@Seluj78](https://github.com/Seluj78) ([`6053770`](https://github.com/agent-of-empires/agent-of-empires/commit/6053770dc4990a966cd3c96e8097ff11fcb4a34f))
- **web:** Model channel, Gemini modes, media payloads, approval + TUI fixes in [#1929](https://github.com/agent-of-empires/agent-of-empires/pull/1929) by [@Seluj78](https://github.com/Seluj78) ([`a85a88b`](https://github.com/agent-of-empires/agent-of-empires/commit/a85a88be3aa540d25a6d1824fa9077f5de230d90))
- **xtask:** Optional --watch flag for cargo xtask dev to auto-rebuild and restart the backend in [#1983](https://github.com/agent-of-empires/agent-of-empires/pull/1983) by [@Seluj78](https://github.com/Seluj78) ([`3d701c3`](https://github.com/agent-of-empires/agent-of-empires/commit/3d701c3d6938f799e688995792c5020a77df50b4))
- **web:** Add oxfmt formatter (phase 1 of 3 — config + disabled CI) in [#1966](https://github.com/agent-of-empires/agent-of-empires/pull/1966) by [@Eric162](https://github.com/Eric162) ([`b318482`](https://github.com/agent-of-empires/agent-of-empires/commit/b318482ed0adce65301d3ba26d028fea4b3fd2cb))
- **serve:** Tee session-scoped tracing into per-session acp worker logs in [#1988](https://github.com/agent-of-empires/agent-of-empires/pull/1988) by [@Seluj78](https://github.com/Seluj78) ([`a23fc75`](https://github.com/agent-of-empires/agent-of-empires/commit/a23fc75a231ad8506c6cb393c93fd2a7ed2da501))
- **settings:** Migrate all web settings sections to the schema-driven renderer in [#1987](https://github.com/agent-of-empires/agent-of-empires/pull/1987) by [@Seluj78](https://github.com/Seluj78) ([`2a3fe08`](https://github.com/agent-of-empires/agent-of-empires/commit/2a3fe0884c9e7334285fad525402078bf32fb83f))
- **acp:** Forward configured MCP servers to agents via newSession/loadSession in [#1984](https://github.com/agent-of-empires/agent-of-empires/pull/1984) by [@Seluj78](https://github.com/Seluj78) ([`a7dd956`](https://github.com/agent-of-empires/agent-of-empires/commit/a7dd956666b11a3d16637cf9ca7dc8736e457e2a))


### Other

- Merge pull request #1973 from agent-of-empires/dependabot/npm_and_yarn/acp-worker/aoe-agent/ai-sdk-4480d72800 in [#1973](https://github.com/agent-of-empires/agent-of-empires/pull/1973) by [@njbrake](https://github.com/njbrake) ([`3729665`](https://github.com/agent-of-empires/agent-of-empires/commit/3729665d06cfa7e379051feb2550e785a5f4753d))
- Merge pull request #1979 from agent-of-empires/default-branch-in-project-viewer-editor in [#1979](https://github.com/agent-of-empires/agent-of-empires/pull/1979) by [@njbrake](https://github.com/njbrake) ([`79c4093`](https://github.com/agent-of-empires/agent-of-empires/commit/79c40939604528dc07ee61e5343d08b347c8c9ac))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.10.0...v1.10.1
## [1.10.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.10.0) - 2026-06-03



### Bug Fixes

- **cockpit:** Bump claude-agent-acp floor to 0.39.0 in [#1607](https://github.com/agent-of-empires/agent-of-empires/pull/1607) by [@Seluj78](https://github.com/Seluj78) ([`b841cb5`](https://github.com/agent-of-empires/agent-of-empires/commit/b841cb517c2d8fb81c91dbe463fbc5b5b4415c59))
- **tui:** Group scratch sessions under "scratch" in project sort in [#1618](https://github.com/agent-of-empires/agent-of-empires/pull/1618) by [@njbrake](https://github.com/njbrake) ([`777e31a`](https://github.com/agent-of-empires/agent-of-empires/commit/777e31a95f2faeb404201a8f239d497ec74377e8))
- **tui:** Remove FORCE_COLOR override from agent launch env in [#1619](https://github.com/agent-of-empires/agent-of-empires/pull/1619) by [@kafai-lam](https://github.com/kafai-lam) ([`6c1c2a7`](https://github.com/agent-of-empires/agent-of-empires/commit/6c1c2a71b4ae1dce614652cabf3bca2e1342b095))
- **tui:** Keep the agent preview from clipping; single-source the preview geometry in [#1621](https://github.com/agent-of-empires/agent-of-empires/pull/1621) by [@njbrake](https://github.com/njbrake) ([`0f2ce94`](https://github.com/agent-of-empires/agent-of-empires/commit/0f2ce94c0db4e58d698affb0ccbe0bda56b9692d))
- Horizontal scroll for long path inputs in TUI in [#1634](https://github.com/agent-of-empires/agent-of-empires/pull/1634) by [@handiism](https://github.com/handiism) ([`4a61e83`](https://github.com/agent-of-empires/agent-of-empires/commit/4a61e83043e31a13e329568555de360b6ee5fd65))
- Honor repo config sandbox.default_image in aoe add in [#1658](https://github.com/agent-of-empires/agent-of-empires/pull/1658) ([`ce67c52`](https://github.com/agent-of-empires/agent-of-empires/commit/ce67c52b63f3dc46945aa0ed54c7e0a9518902bf))
- Show full merged hook list before running hooks in [#1655](https://github.com/agent-of-empires/agent-of-empires/pull/1655) ([`6c04ba3`](https://github.com/agent-of-empires/agent-of-empires/commit/6c04ba328459f69b09b4fdad5e5b6e6bafe9c5b1))
- **tui:** Run session stop on a background thread in [#1624](https://github.com/agent-of-empires/agent-of-empires/pull/1624) by [@njbrake](https://github.com/njbrake) ([`6c0e78a`](https://github.com/agent-of-empires/agent-of-empires/commit/6c0e78a3d8c9be347ed6213606375578a5ba32b5))
- **cockpit:** Scroll long diff lines in Edit/Write tool card on mobile by [@Seluj78](https://github.com/Seluj78) ([`e785b80`](https://github.com/agent-of-empires/agent-of-empires/commit/e785b8095806e709b0dbc866c14c4caec7c29251))
- **cockpit:** Make ConfigOptionCategory forward-compatible on the TS and Rust sides by [@Seluj78](https://github.com/Seluj78) ([`e56c53f`](https://github.com/agent-of-empires/agent-of-empires/commit/e56c53f09f47f905e1f0fb4c4f541dd8fd9380fe))
- **server:** Demote loopback bypass logs to debug by [@Seluj78](https://github.com/Seluj78) ([`5278f5a`](https://github.com/agent-of-empires/agent-of-empires/commit/5278f5a41f3917f710077b540d10c5614577b465))
- **web:** Hide multi-repo workspaces from wizard Recent projects list by [@Seluj78](https://github.com/Seluj78) ([`a21b3fc`](https://github.com/agent-of-empires/agent-of-empires/commit/a21b3fc773b48ef773d440b192e5456992330c59))
- **cockpit:** Bound expanded queued and rejected prompt rows by [@Seluj78](https://github.com/Seluj78) ([`fb7237c`](https://github.com/agent-of-empires/agent-of-empires/commit/fb7237c44885295499d9dda3e595893e6426cee3))
- **serve:** Surface real create-session errors on the web dashboard by [@Seluj78](https://github.com/Seluj78) ([`216b30d`](https://github.com/agent-of-empires/agent-of-empires/commit/216b30df163292893b1d64948202d5cbb1fb480d))
- **cockpit:** Settle tool card to a terminal state when stopped mid-execution in [#1666](https://github.com/agent-of-empires/agent-of-empires/pull/1666) by [@Seluj78](https://github.com/Seluj78) ([`2c3f897`](https://github.com/agent-of-empires/agent-of-empires/commit/2c3f897b67c5ab8fbf9e6f37a876632958c1d939))
- **session:** Close cross-instance race on Claude session-id capture in [#1735](https://github.com/agent-of-empires/agent-of-empires/pull/1735) by [@jerome-benoit](https://github.com/jerome-benoit) ([`28dbb3b`](https://github.com/agent-of-empires/agent-of-empires/commit/28dbb3b5a8a010495c6d0e616fa9ec9612f84c99))
- **tui:** Chunk large live-send pastes so they don't overflow ARG_MAX in [#1761](https://github.com/agent-of-empires/agent-of-empires/pull/1761) by [@njbrake](https://github.com/njbrake) ([`449a051`](https://github.com/agent-of-empires/agent-of-empires/commit/449a05124be2f460157274ea36a0df84a8a3be2d))
- **session:** Split agent_session_id into observation and resume intent in [#1731](https://github.com/agent-of-empires/agent-of-empires/pull/1731) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9e20052`](https://github.com/agent-of-empires/agent-of-empires/commit/9e20052990012fd2e2671de5c4263e0a0433afe8))
- **session:** Wipe hook sidecar in cascade cleanup + tighten sidecar tests and docs in [#1765](https://github.com/agent-of-empires/agent-of-empires/pull/1765) by [@jerome-benoit](https://github.com/jerome-benoit) ([`76f1922`](https://github.com/agent-of-empires/agent-of-empires/commit/76f1922082925971c37b6f30a992159e61000a22))
- **tui:** Highlight delete-dialog checkbox rows + guard stale hover rects in [#1779](https://github.com/agent-of-empires/agent-of-empires/pull/1779) by [@njbrake](https://github.com/njbrake) ([`489a76a`](https://github.com/agent-of-empires/agent-of-empires/commit/489a76a6341a03eec419f0f64d4fcceac225cabe))
- **web:** Stop settings fold collapsing on initial profile resolution by [@Seluj78](https://github.com/Seluj78) ([`5625cad`](https://github.com/agent-of-empires/agent-of-empires/commit/5625cadc2e091169a0028f5fa91fb0324025b9e5))
- **cockpit:** Show tool state in WorkingSpinner during tool execution by [@Seluj78](https://github.com/Seluj78) ([`ffc5b64`](https://github.com/agent-of-empires/agent-of-empires/commit/ffc5b64c39f601dff3bb399942caa42832110070))
- **web:** Restore terminal select-to-copy via OSC 52 after xterm.js swap by [@Seluj78](https://github.com/Seluj78) ([`6ffb5ff`](https://github.com/agent-of-empires/agent-of-empires/commit/6ffb5ff7cb1975761070d51b65e70ed56edc9d73))
- **cockpit:** Disarm resume-idle watchdog on first inbound notification by [@Seluj78](https://github.com/Seluj78) ([`2848a48`](https://github.com/agent-of-empires/agent-of-empires/commit/2848a48c5fa42031264e64988298f159690795cf))
- **cockpit:** Wake idle-dormant workers from the web composer by [@Seluj78](https://github.com/Seluj78) ([`bd85c25`](https://github.com/agent-of-empires/agent-of-empires/commit/bd85c25ac9647e3c55cf394b74f1011c37c736f1))
- **web:** Align wizard custom-agent Playwright assertion with updated notice copy by [@Seluj78](https://github.com/Seluj78) ([`fd0b829`](https://github.com/agent-of-empires/agent-of-empires/commit/fd0b82926e6cf77fd6b98beaa46fdbbf3689905f))
- **cockpit:** Preserve context across reversible shutdown by [@Seluj78](https://github.com/Seluj78) ([`42f879d`](https://github.com/agent-of-empires/agent-of-empires/commit/42f879da954e7c9795aafa6bdcf2e3cefaaca106))
- **cockpit:** Keep PromptCapabilities durable and propagate attachment write failures by [@Seluj78](https://github.com/Seluj78) ([`0118265`](https://github.com/agent-of-empires/agent-of-empires/commit/0118265d3a23c186d7609887781064b51a6200c7))
- **cockpit:** Resolve idle auto-stop per session profile and recover dormant marker by [@Seluj78](https://github.com/Seluj78) ([`a9cecde`](https://github.com/agent-of-empires/agent-of-empires/commit/a9cecde827d5dbfffca5458df154f5aa92f6729e))
- **server:** Harden cockpit attachment intake and agent validation by [@Seluj78](https://github.com/Seluj78) ([`bf25e25`](https://github.com/agent-of-empires/agent-of-empires/commit/bf25e25fe109b8a81b4fa729f5dfcb59d70f773f))
- **server:** Thread session profile into cockpit spawn regardless of sandboxing by [@Seluj78](https://github.com/Seluj78) ([`a1b546a`](https://github.com/agent-of-empires/agent-of-empires/commit/a1b546a5cfffd176b3a51dd1a8fb46784d76b1b3))
- **web:** Preserve staged attachments when cockpit prompt send fails by [@Seluj78](https://github.com/Seluj78) ([`f4f8670`](https://github.com/agent-of-empires/agent-of-empires/commit/f4f86705e262eced8a23c7618feff38d7521c5c1))
- **web:** Validate diff-comments payload shape before rendering the card by [@Seluj78](https://github.com/Seluj78) ([`4ad3e54`](https://github.com/agent-of-empires/agent-of-empires/commit/4ad3e54f865205ccf3299be7057c5680051f8b94))
- **web:** Reconcile staged attachments on capability change and cap intake before encoding by [@Seluj78](https://github.com/Seluj78) ([`3ec826f`](https://github.com/agent-of-empires/agent-of-empires/commit/3ec826f56b0e5c1154b29006bca3254dbc7c0cb9))
- **web:** Stop infinite re-drain of cockpit prompts rejected with 4xx by [@Seluj78](https://github.com/Seluj78) ([`52563a1`](https://github.com/agent-of-empires/agent-of-empires/commit/52563a149118d08a5f7cfc7f3722c19f508556df))
- **web:** Scope OSC 52 clipboard arm to its own drag by [@Seluj78](https://github.com/Seluj78) ([`b10d0e6`](https://github.com/agent-of-empires/agent-of-empires/commit/b10d0e6eca3a6f32fa6e5229b079522081a62293))
- **web:** Unify wizard ReviewStep cockpit predicate with AgentStep by [@Seluj78](https://github.com/Seluj78) ([`703bb1c`](https://github.com/agent-of-empires/agent-of-empires/commit/703bb1c3f6ccd60e9cfd9959026af600446db5d5))
- **web:** Normalize leading/trailing slashes in sidebar group_path bucketing by [@Seluj78](https://github.com/Seluj78) ([`08dbe52`](https://github.com/agent-of-empires/agent-of-empires/commit/08dbe52d0da934a889d6105b085f57719204f46c))
- **serve:** Persist session triage/notification/diff-base before mutating memory by [@Seluj78](https://github.com/Seluj78) ([`4fc5df7`](https://github.com/agent-of-empires/agent-of-empires/commit/4fc5df79db8e56b460dc8baefe0121462634c9ea))
- **cockpit:** Deliver the first prompt after idle auto-stop instead of dropping it with a 404 by [@Seluj78](https://github.com/Seluj78) ([`32a7e4e`](https://github.com/agent-of-empires/agent-of-empires/commit/32a7e4e74c8d27a7b098ba350582c488635d9365))
- **hooks:** Replace shell session_id extractor with Rust subcommand in [#1769](https://github.com/agent-of-empires/agent-of-empires/pull/1769) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3226c19`](https://github.com/agent-of-empires/agent-of-empires/commit/3226c197e9aed09698bc9c6f484d3de5111aaf20))
- **cockpit:** Surface OpenCode's real modes in the mode picker (#1764) in [#1770](https://github.com/agent-of-empires/agent-of-empires/pull/1770) by [@Seluj78](https://github.com/Seluj78) ([`cea4ffd`](https://github.com/agent-of-empires/agent-of-empires/commit/cea4ffd6a0afe81dc0c5fe69743004e1169c167e))
- Reduce live mode echo latency in [#1829](https://github.com/agent-of-empires/agent-of-empires/pull/1829) by [@njbrake](https://github.com/njbrake) ([`56b1ccd`](https://github.com/agent-of-empires/agent-of-empires/commit/56b1ccd611e7597a0cda57a23201073314a9c7e1))
- **session:** Harden AOE_INSTANCE_ID validation across path-join and shell-interpolation consumers in [#1803](https://github.com/agent-of-empires/agent-of-empires/pull/1803) by [@jerome-benoit](https://github.com/jerome-benoit) ([`7236d5a`](https://github.com/agent-of-empires/agent-of-empires/commit/7236d5af628040c0d078d1cad8cb851c69e759b4))
- **session:** Align tmux env AOE_CAPTURED_SESSION_ID with disk on persist CAS skip in [#1804](https://github.com/agent-of-empires/agent-of-empires/pull/1804) by [@jerome-benoit](https://github.com/jerome-benoit) ([`4d42d85`](https://github.com/agent-of-empires/agent-of-empires/commit/4d42d85f94146f5c85f90eeae8a3790f4324fe80))
- **infra:** Skip pr template check on edited dependabot prs in [#1857](https://github.com/agent-of-empires/agent-of-empires/pull/1857) by [@Seluj78](https://github.com/Seluj78) ([`245fb5f`](https://github.com/agent-of-empires/agent-of-empires/commit/245fb5f713fae135010e4bfcf760d775da09dc02))
- **telemetry:** Dedup the exit usage_snapshot against the boot one by [@njbrake](https://github.com/njbrake) ([`74c2909`](https://github.com/agent-of-empires/agent-of-empires/commit/74c2909d48d1dd779dae7293a240d2ed32726ce2))
- **web:** Handle CRLF line endings in diffPair in [#1893](https://github.com/agent-of-empires/agent-of-empires/pull/1893) by [@Eric162](https://github.com/Eric162) ([`bc0968e`](https://github.com/agent-of-empires/agent-of-empires/commit/bc0968eec938620cb866420ac8c8e710c2c84fec))
- **cockpit:** Clear dormant resume_intent on cockpit_enable in [#1884](https://github.com/agent-of-empires/agent-of-empires/pull/1884) by [@jerome-benoit](https://github.com/jerome-benoit) ([`5c3cd8d`](https://github.com/agent-of-empires/agent-of-empires/commit/5c3cd8dbbfa629d99d1c8dc9716b959bc2c8c689))
- **recovery:** Timeout hung on_launch hook to release recovery lock in [#1872](https://github.com/agent-of-empires/agent-of-empires/pull/1872) by [@jerome-benoit](https://github.com/jerome-benoit) ([`31477e1`](https://github.com/agent-of-empires/agent-of-empires/commit/31477e1780d34af6407dbf5d9cdaaa32e2e57509))
- **sandbox:** Resolve container terminal login shell, add container_shell override in [#1862](https://github.com/agent-of-empires/agent-of-empires/pull/1862) by [@Seluj78](https://github.com/Seluj78) ([`4f4befd`](https://github.com/agent-of-empires/agent-of-empires/commit/4f4befd00423b97d38d198c2b47dce6345864a95))
- **session:** Kill all tmux session kinds on remove and recovery paths in [#1867](https://github.com/agent-of-empires/agent-of-empires/pull/1867) by [@jerome-benoit](https://github.com/jerome-benoit) ([`2d1e555`](https://github.com/agent-of-empires/agent-of-empires/commit/2d1e555eb200b170c5ec6c3772ffebd64dda459b))
- **ci:** Fix weekly release-PR schedule drops and template-check false positive in [#1900](https://github.com/agent-of-empires/agent-of-empires/pull/1900) by [@Seluj78](https://github.com/Seluj78) ([`ec44d00`](https://github.com/agent-of-empires/agent-of-empires/commit/ec44d00f6ceb3a9de752eeda5b762d7d76877566))
- **telemetry:** Correct create counter, send-failure handling, and aggregation accuracy in [#1898](https://github.com/agent-of-empires/agent-of-empires/pull/1898) by [@Seluj78](https://github.com/Seluj78) ([`e280c3e`](https://github.com/agent-of-empires/agent-of-empires/commit/e280c3eea786fc8790bb8c80817c151f88c99114))
- **web:** Activate cockpit_seen telemetry signal in [#1896](https://github.com/agent-of-empires/agent-of-empires/pull/1896) by [@Seluj78](https://github.com/Seluj78) ([`5f4c6d6`](https://github.com/agent-of-empires/agent-of-empires/commit/5f4c6d63b28bd94e3f5f86452b3cbe22cb55b868))
- **session:** Gate RECOVERY_HOOK_TIMEOUT_FLOOR to debug builds in [#1915](https://github.com/agent-of-empires/agent-of-empires/pull/1915) by [@njbrake](https://github.com/njbrake) ([`e7f57ab`](https://github.com/agent-of-empires/agent-of-empires/commit/e7f57ab707f4fc225b7634da65b9666bc802438c))


### Features

- **tui:** New session from saved project picker in [#1608](https://github.com/agent-of-empires/agent-of-empires/pull/1608) by [@markphilipp](https://github.com/markphilipp) ([`90c5624`](https://github.com/agent-of-empires/agent-of-empires/commit/90c56243ac4e5530940770a154749937b939ab4b))
- **tui:** Footer indicator when another aoe TUI is watching in [#1622](https://github.com/agent-of-empires/agent-of-empires/pull/1622) by [@njbrake](https://github.com/njbrake) ([`11cf893`](https://github.com/agent-of-empires/agent-of-empires/commit/11cf89329be9bd6165bbedc0381dffd29fb37eea))
- **sandbox:** Add named volume_ignores_strategy for macOS VirtioFS in [#1652](https://github.com/agent-of-empires/agent-of-empires/pull/1652) by [@Davicittod](https://github.com/Davicittod) ([`2e68d91`](https://github.com/agent-of-empires/agent-of-empires/commit/2e68d91594696fa10fce205fbbd83c248f44d24e))
- **tui:** Expose mouse-capture toggle in Settings in [#1662](https://github.com/agent-of-empires/agent-of-empires/pull/1662) ([`96b45eb`](https://github.com/agent-of-empires/agent-of-empires/commit/96b45eb10edda182b7410a8cdd9883015a0e48e4))
- **tui:** Guard against accidental exit (Ctrl+Q + confirm-before-quit) in [#1665](https://github.com/agent-of-empires/agent-of-empires/pull/1665) by [@njbrake](https://github.com/njbrake) ([`10462e2`](https://github.com/agent-of-empires/agent-of-empires/commit/10462e282510996af3ed681e81dfe125d2fa0930))
- **cockpit:** Surface queued-prompt count on sidebar session rows by [@Seluj78](https://github.com/Seluj78) ([`b504e6b`](https://github.com/agent-of-empires/agent-of-empires/commit/b504e6bed710e893ec59d6d89f1646adb8f02e37))
- **web:** Fold new-session Session step behind Advanced, leave only title visible by [@Seluj78](https://github.com/Seluj78) ([`40512d8`](https://github.com/agent-of-empires/agent-of-empires/commit/40512d8302c85c46ceca37ab10c21e97f5a49bbd))
- **web:** Match TUI settings grouping, hide low-level knobs behind Advanced fold by [@Seluj78](https://github.com/Seluj78) ([`6d4b7a1`](https://github.com/agent-of-empires/agent-of-empires/commit/6d4b7a1e887230cdc5daf02a6c778ff3762f4bf6))
- **web:** First-run interactive tutorial for the dashboard by [@Seluj78](https://github.com/Seluj78) ([`bb4871d`](https://github.com/agent-of-empires/agent-of-empires/commit/bb4871dfd7889ea6593183455446be565520b1a9))
- **web:** Add "New scratch session" to the command palette by [@Seluj78](https://github.com/Seluj78) ([`922d454`](https://github.com/agent-of-empires/agent-of-empires/commit/922d454c93d60a3b362f18a8748b8f7694745078))
- **web:** Drag project headers to reorder sidebar groups by [@Seluj78](https://github.com/Seluj78) ([`b4f8cb8`](https://github.com/agent-of-empires/agent-of-empires/commit/b4f8cb84a8dd68d722d8dbbede6dc1359924642d))
- **sandbox:** Optional SELinux relabel (:z) on bind mounts in [#1683](https://github.com/agent-of-empires/agent-of-empires/pull/1683) by [@alepar](https://github.com/alepar) ([`5c46bda`](https://github.com/agent-of-empires/agent-of-empires/commit/5c46bda7b79cc769e6ad09ed4867f33a94767f8e))
- **github:** Add GitHub client and token-resolution auth foundation in [#1681](https://github.com/agent-of-empires/agent-of-empires/pull/1681) by [@Seluj78](https://github.com/Seluj78) ([`47b76be`](https://github.com/agent-of-empires/agent-of-empires/commit/47b76be0a6089a659bf645e3e08e6a7f2baa5852))
- **tui:** Tmux-style leader + collapsible sidebar in live mode in [#1773](https://github.com/agent-of-empires/agent-of-empires/pull/1773) by [@njbrake](https://github.com/njbrake) ([`a9cc076`](https://github.com/agent-of-empires/agent-of-empires/commit/a9cc0765c16cb1ea9b19f9a03745f41d030ffef6))
- **tui:** Add hover highlighting to confirm-style dialog buttons by [@njbrake](https://github.com/njbrake) ([`5d38b82`](https://github.com/agent-of-empires/agent-of-empires/commit/5d38b82987e1183be82ea830723fc16ca3d01f3d))
- **web:** Measure keystroke-to-echo latency in the dashboard terminal by [@Seluj78](https://github.com/Seluj78) ([`68ed5ea`](https://github.com/agent-of-empires/agent-of-empires/commit/68ed5ea50bbcb558bc5e310682e7e7cf1b00e445))
- **web:** Render user-defined groups as a sidebar axis by [@Seluj78](https://github.com/Seluj78) ([`a504c96`](https://github.com/agent-of-empires/agent-of-empires/commit/a504c9684a8c70eadb227d0157bba5bf2f99015b))
- **cockpit:** Auto-stop idle workers past a configurable timeout by [@Seluj78](https://github.com/Seluj78) ([`05bada3`](https://github.com/agent-of-empires/agent-of-empires/commit/05bada3d0687d710805f2acd850b0447fdd02348))
- **update:** Document shell completions and hint to refresh them on update by [@Seluj78](https://github.com/Seluj78) ([`25ba00f`](https://github.com/agent-of-empires/agent-of-empires/commit/25ba00f1efe681a9a6e076df36727b1102dab19e))
- **cockpit:** First-class event type for diff-comments prompts by [@Seluj78](https://github.com/Seluj78) ([`32859b6`](https://github.com/agent-of-empires/agent-of-empires/commit/32859b68bcfc732187b2664d3e028bd62a66344b))
- **web:** Add per-session cockpit toggle to the session wizard by [@Seluj78](https://github.com/Seluj78) ([`2842021`](https://github.com/agent-of-empires/agent-of-empires/commit/28420214035bc0fc4c9dd9f022c12a8f3ddda057))
- **cockpit:** Real attachment support in composer (image / audio / resource, paste & drop) by [@Seluj78](https://github.com/Seluj78) ([`b1dc7ae`](https://github.com/agent-of-empires/agent-of-empires/commit/b1dc7ae81855c27b0168fc45dc153e57286ea18d))
- **cockpit:** Support custom agents in web cockpit by [@Seluj78](https://github.com/Seluj78) ([`5f8089d`](https://github.com/agent-of-empires/agent-of-empires/commit/5f8089d4274bf7acfc56b6d3700fb80912368f08))
- **cockpit:** Always-available agent switcher (CLI + web) by [@Seluj78](https://github.com/Seluj78) ([`dac94e2`](https://github.com/agent-of-empires/agent-of-empires/commit/dac94e20265cf50f3cc7f269fbdf2a66b87c6f90))
- **cockpit:** Observable, force-stoppable cancel that kills runaway loops by [@Seluj78](https://github.com/Seluj78) ([`3eb47ad`](https://github.com/agent-of-empires/agent-of-empires/commit/3eb47adbd16382ed24a1b1e70d6c8b8d029d3e0e))
- **web:** Move "Switch agent" from composer toolbar to sidebar context menu by [@Seluj78](https://github.com/Seluj78) ([`61b816e`](https://github.com/agent-of-empires/agent-of-empires/commit/61b816e7fcb82cd759f585cc8fcadc0ef6579a42))
- **cockpit:** Render markdown in the TUI transcript by [@Seluj78](https://github.com/Seluj78) ([`5500ca2`](https://github.com/agent-of-empires/agent-of-empires/commit/5500ca23d6b30162e21a07a05afb71e0eff5fc28))
- **cockpit:** Queued-prompt UI above the TUI composer by [@Seluj78](https://github.com/Seluj78) ([`1612e8b`](https://github.com/agent-of-empires/agent-of-empires/commit/1612e8bec54452d24277c37245e74902327629b9))
- **cockpit:** Paginate replay endpoint for large sessions by [@Seluj78](https://github.com/Seluj78) ([`112864d`](https://github.com/agent-of-empires/agent-of-empires/commit/112864d0c441f6fe2f8107eb66e973334e11db2b))
- **cockpit:** Slash-command picker in the TUI composer by [@Seluj78](https://github.com/Seluj78) ([`148ca5d`](https://github.com/agent-of-empires/agent-of-empires/commit/148ca5db1eeaddbaa0b50f3073bbaee6537b890d))
- **cockpit:** Per-kind tool cards in the TUI cockpit transcript by [@Seluj78](https://github.com/Seluj78) ([`6ca8377`](https://github.com/agent-of-empires/agent-of-empires/commit/6ca837790b25d7bf0f1677f55dbe762e8944b18b))
- **tui:** @ file-mention picker in the cockpit composer in [#1733](https://github.com/agent-of-empires/agent-of-empires/pull/1733) by [@Seluj78](https://github.com/Seluj78) ([`eda97b9`](https://github.com/agent-of-empires/agent-of-empires/commit/eda97b90728ca7de22b06f6b855a0a12d3c1ff96))
- **web:** Add VITE_PROXY to point the dev server at any aoe serve in [#1771](https://github.com/agent-of-empires/agent-of-empires/pull/1771) by [@Eric162](https://github.com/Eric162) ([`4f2d29f`](https://github.com/agent-of-empires/agent-of-empires/commit/4f2d29fbd1bc67aaa2dfc7cabbe6b7ce19a99410))
- **file-watch:** Introduce FileWatchService primitive; migrate logging consumer in [#1734](https://github.com/agent-of-empires/agent-of-empires/pull/1734) by [@jerome-benoit](https://github.com/jerome-benoit) ([`38b4264`](https://github.com/agent-of-empires/agent-of-empires/commit/38b4264ec1681b78efea859a5074b2dd7b4c79f7))
- One-command hot-reload dev workflow for the web dashboard (cargo xtask dev) in [#1729](https://github.com/agent-of-empires/agent-of-empires/pull/1729) by [@Seluj78](https://github.com/Seluj78) ([`329d7c0`](https://github.com/agent-of-empires/agent-of-empires/commit/329d7c07489c867e590c2f895e9fc9d7b753cb6e))
- Add split (side-by-side) diff view to web and TUI in [#1806](https://github.com/agent-of-empires/agent-of-empires/pull/1806) by [@peteski22](https://github.com/peteski22) ([`bdcbf60`](https://github.com/agent-of-empires/agent-of-empires/commit/bdcbf60bd618ce76a4ddb991613dd48d61ef6e9d))
- **web:** Dedicated Profiles page with read-only lifecycle hooks in [#1757](https://github.com/agent-of-empires/agent-of-empires/pull/1757) by [@Seluj78](https://github.com/Seluj78) ([`0af36cc`](https://github.com/agent-of-empires/agent-of-empires/commit/0af36cc05c3b0eaeee768ea3aed0f1a31fc4c227))
- Copy a changed file's relative path from the diff file list (web + TUI) in [#1825](https://github.com/agent-of-empires/agent-of-empires/pull/1825) by [@peteski22](https://github.com/peteski22) ([`9ecb48f`](https://github.com/agent-of-empires/agent-of-empires/commit/9ecb48f33232b5cb1b9da29cc8a0427ce53aa761))
- **session:** Auto-stop idle tmux sessions for inactivity in [#1777](https://github.com/agent-of-empires/agent-of-empires/pull/1777) by [@Seluj78](https://github.com/Seluj78) ([`638d312`](https://github.com/agent-of-empires/agent-of-empires/commit/638d3125431a3b78f5cb2f7eef5a6edd39265b31))
- Publish aoe skill to the Hermes Agent Skills Hub in [#1860](https://github.com/agent-of-empires/agent-of-empires/pull/1860) by [@njbrake](https://github.com/njbrake) ([`f50782b`](https://github.com/agent-of-empires/agent-of-empires/commit/f50782b0712edddcfa2d0ff87f3ea09332b9f51c))
- Add anonymous opt-in usage telemetry in [#1863](https://github.com/agent-of-empires/agent-of-empires/pull/1863) by [@njbrake](https://github.com/njbrake) ([`ce1cdd4`](https://github.com/agent-of-empires/agent-of-empires/commit/ce1cdd4f06863e0ffb3070b1abf7757393dd15aa))


### Other

- Merge pull request #1871 from agent-of-empires/fix/telemetry-duplicate-snapshots in [#1871](https://github.com/agent-of-empires/agent-of-empires/pull/1871) by [@njbrake](https://github.com/njbrake) ([`f94fad4`](https://github.com/agent-of-empires/agent-of-empires/commit/f94fad4c2ee53bf7b88444aa1738ea4a1c0ef2c6))


### Performance

- **tui:** Move live-send preview capture off the render thread in [#1775](https://github.com/agent-of-empires/agent-of-empires/pull/1775) by [@njbrake](https://github.com/njbrake) ([`a747137`](https://github.com/agent-of-empires/agent-of-empires/commit/a7471373a0f9729e9a4cebc73cfce51933d3d0ce))
- **tui:** Capture every preview off the render thread, not just the agent in [#1824](https://github.com/agent-of-empires/agent-of-empires/pull/1824) by [@njbrake](https://github.com/njbrake) ([`8425433`](https://github.com/agent-of-empires/agent-of-empires/commit/8425433d8b6fd8361e178812763827f7a5ce3691))



### New Contributors

- [@Davicittod](https://github.com/Davicittod) made their first contribution in [#1652](https://github.com/agent-of-empires/agent-of-empires/pull/1652)
- [@handiism](https://github.com/handiism) made their first contribution in [#1634](https://github.com/agent-of-empires/agent-of-empires/pull/1634)
- [@markphilipp](https://github.com/markphilipp) made their first contribution in [#1608](https://github.com/agent-of-empires/agent-of-empires/pull/1608)
- [@kafai-lam](https://github.com/kafai-lam) made their first contribution in [#1619](https://github.com/agent-of-empires/agent-of-empires/pull/1619)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.9.5...v1.10.0
## [1.9.5](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.9.5) - 2026-05-29



### Bug Fixes

- **tui:** Show top preview row in live mode when info header is hidden in [#1604](https://github.com/agent-of-empires/agent-of-empires/pull/1604) by [@njbrake](https://github.com/njbrake) ([`45bacae`](https://github.com/agent-of-empires/agent-of-empires/commit/45bacae6701dbedbea4b2ac20f02fb510e5de82e))


### Features

- **tui:** Mouse click + hover support across dialogs, settings, diff in [#1593](https://github.com/agent-of-empires/agent-of-empires/pull/1593) by [@njbrake](https://github.com/njbrake) ([`47d5355`](https://github.com/agent-of-empires/agent-of-empires/commit/47d5355353a41d8f7ac01af67cdddf9bf348a1e5))
- **tui:** First-run intro walkthrough with theme + attach-mode picks in [#1605](https://github.com/agent-of-empires/agent-of-empires/pull/1605) by [@njbrake](https://github.com/njbrake) ([`02f404d`](https://github.com/agent-of-empires/agent-of-empires/commit/02f404d588b6597e03b715409ab9e3977f2a1d23))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.9.4...v1.9.5
## [1.9.4](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.9.4) - 2026-05-28



### Bug Fixes

- **tui:** Wrap multiline live-send pastes in bracketed paste markers in [#1553](https://github.com/agent-of-empires/agent-of-empires/pull/1553) by [@njbrake](https://github.com/njbrake) ([`26f5a39`](https://github.com/agent-of-empires/agent-of-empires/commit/26f5a394e0e6e3bc798d995f93b64511718b69be))
- **tui:** Wrap settings descriptions instead of clipping them in [#1552](https://github.com/agent-of-empires/agent-of-empires/pull/1552) by [@njbrake](https://github.com/njbrake) ([`80370ef`](https://github.com/agent-of-empires/agent-of-empires/commit/80370ef47a7f8970542fad6bd74dfe3811c62055))
- **session:** Anchor Claude session poller to its own session id in [#1523](https://github.com/agent-of-empires/agent-of-empires/pull/1523) by [@itisaevalex](https://github.com/itisaevalex) ([`bbceca5`](https://github.com/agent-of-empires/agent-of-empires/commit/bbceca582f500179ae7bfe6c58a2e7a9856a5b44))
- **tui:** Route 'm' and live mode to the paired terminal pane in Terminal view in [#1561](https://github.com/agent-of-empires/agent-of-empires/pull/1561) by [@njbrake](https://github.com/njbrake) ([`ef9ac2d`](https://github.com/agent-of-empires/agent-of-empires/commit/ef9ac2dd5ec2272e8c11a9086f97555f2e2ecfc9))
- **tui:** Prune source profile's empty group after restart-to-different-profile in [#1463](https://github.com/agent-of-empires/agent-of-empires/pull/1463) by [@BTForIT](https://github.com/BTForIT) ([`828bc3a`](https://github.com/agent-of-empires/agent-of-empires/commit/828bc3a4c476fb25d4cf6843f05bf32f252dbaae))
- **tui:** Show correct Enter/Tab labels in help overlay in [#1567](https://github.com/agent-of-empires/agent-of-empires/pull/1567) by [@njbrake](https://github.com/njbrake) ([`ab37c7f`](https://github.com/agent-of-empires/agent-of-empires/commit/ab37c7f59437117f5dcfd74d0186faf50dbc470f))
- **tui:** Size preview pane around info panel + add i toggle to Terminal/Tool views in [#1570](https://github.com/agent-of-empires/agent-of-empires/pull/1570) by [@njbrake](https://github.com/njbrake) ([`4a8fa5c`](https://github.com/agent-of-empires/agent-of-empires/commit/4a8fa5ce0d5885c04dafbbe4a757ec30b83e946a))
- **tui:** Make w jump to next waiting in Attention in [#1571](https://github.com/agent-of-empires/agent-of-empires/pull/1571) by [@grepsedawk](https://github.com/grepsedawk) ([`57833ed`](https://github.com/agent-of-empires/agent-of-empires/commit/57833ed420857f30269af2477a6a094cd744c323))
- **web:** Use bracketed paste for Shift+Enter in terminal in [#1560](https://github.com/agent-of-empires/agent-of-empires/pull/1560) by [@Eric162](https://github.com/Eric162) ([`16d91ad`](https://github.com/agent-of-empires/agent-of-empires/commit/16d91ad76450c54a3f2709db631118dd67504a09))
- **web:** Cut first-session-open WS retry storm from ~60s to <5s in [#1577](https://github.com/agent-of-empires/agent-of-empires/pull/1577) by [@Seluj78](https://github.com/Seluj78) ([`539aadc`](https://github.com/agent-of-empires/agent-of-empires/commit/539aadce01e367b68a427911399a42a3d73cc06a))
- **server,web:** Theme picker reverts after reload, narrow elevation gate to safe preference fields in [#1575](https://github.com/agent-of-empires/agent-of-empires/pull/1575) by [@Seluj78](https://github.com/Seluj78) ([`3990cd5`](https://github.com/agent-of-empires/agent-of-empires/commit/3990cd50504836464eac125bafa6a55e1a4b6a0d))
- **cockpit:** Always append trailing space when picking slash command in [#1573](https://github.com/agent-of-empires/agent-of-empires/pull/1573) by [@Seluj78](https://github.com/Seluj78) ([`e99d7a0`](https://github.com/agent-of-empires/agent-of-empires/commit/e99d7a076ad34ab0d9c413b47d10743f0c86933e))
- **worktree:** Surface fetch failures and apply canonical-remote scoring to explicit base branch in [#1574](https://github.com/agent-of-empires/agent-of-empires/pull/1574) by [@Seluj78](https://github.com/Seluj78) ([`4b27693`](https://github.com/agent-of-empires/agent-of-empires/commit/4b27693ab31958585ed6e9b831435f74d9db9e64))
- **session:** Keep stopped sessions stopped across aoe relaunches in [#1586](https://github.com/agent-of-empires/agent-of-empires/pull/1586) by [@njbrake](https://github.com/njbrake) ([`9a58c04`](https://github.com/agent-of-empires/agent-of-empires/commit/9a58c0402b965b7477f524d6cc4e0b020d71c116))
- **ci:** Build linux releases inside manylinux_2_28 for portable glibc floor in [#1584](https://github.com/agent-of-empires/agent-of-empires/pull/1584) by [@njbrake](https://github.com/njbrake) ([`5849635`](https://github.com/agent-of-empires/agent-of-empires/commit/584963592e0c72f84a7bfcbd72e5e62e0b6153e9))
- **ci:** Gate release workflows behind a required-reviewer environment in [#1594](https://github.com/agent-of-empires/agent-of-empires/pull/1594) by [@njbrake](https://github.com/njbrake) ([`12f65ed`](https://github.com/agent-of-empires/agent-of-empires/commit/12f65edcdbc30e3c17063cf3337e82deb2f90992))


### Features

- **web:** Add opt-in last-activity sort mode to sidebar (#1418) in [#1547](https://github.com/agent-of-empires/agent-of-empires/pull/1547) by [@Seluj78](https://github.com/Seluj78) ([`18f9d09`](https://github.com/agent-of-empires/agent-of-empires/commit/18f9d092a7ada12df93c9e5e8700ee1a7bf2fc81))
- **tui:** Allow preview drag-select outside live mode in [#1556](https://github.com/agent-of-empires/agent-of-empires/pull/1556) by [@njbrake](https://github.com/njbrake) ([`a364cdf`](https://github.com/agent-of-empires/agent-of-empires/commit/a364cdf750d91a9602c9ea4d2617cfd35a2866cd))
- **tui:** Nest Archived section by project and persist auto-unsink on re-enter in [#1557](https://github.com/agent-of-empires/agent-of-empires/pull/1557) by [@njbrake](https://github.com/njbrake) ([`65c1f1b`](https://github.com/agent-of-empires/agent-of-empires/commit/65c1f1bf99742acc9cedf0bc46cd180b74e403a9))
- **cockpit:** Model picker + reasoning effort selector (#1403) in [#1548](https://github.com/agent-of-empires/agent-of-empires/pull/1548) by [@Seluj78](https://github.com/Seluj78) ([`fd954f3`](https://github.com/agent-of-empires/agent-of-empires/commit/fd954f39dabb57e25c31a276146009cba379881a))
- Scratch-directory toggle for new sessions in [#1549](https://github.com/agent-of-empires/agent-of-empires/pull/1549) by [@Seluj78](https://github.com/Seluj78) ([`1c17f53`](https://github.com/agent-of-empires/agent-of-empires/commit/1c17f53428f08fe299b49e4fcdb8e9c054edf054))
- **web:** Pin, archive, and snooze triage on the sidebar in [#1585](https://github.com/agent-of-empires/agent-of-empires/pull/1585) by [@Seluj78](https://github.com/Seluj78) ([`f73cb94`](https://github.com/agent-of-empires/agent-of-empires/commit/f73cb948535c567f986a14a153defdf2d5f23a83))
- **cockpit:** Bump claude-agent-acp floor to 0.38.0 for Opus 4.8 support in [#1603](https://github.com/agent-of-empires/agent-of-empires/pull/1603) by [@Seluj78](https://github.com/Seluj78) ([`75a8ee0`](https://github.com/agent-of-empires/agent-of-empires/commit/75a8ee0bf10f6f8b1d1d95d156eec156cdccfe60))



### New Contributors

- [@Eric162](https://github.com/Eric162) made their first contribution in [#1560](https://github.com/agent-of-empires/agent-of-empires/pull/1560)
- [@grepsedawk](https://github.com/grepsedawk) made their first contribution in [#1571](https://github.com/agent-of-empires/agent-of-empires/pull/1571)
- [@itisaevalex](https://github.com/itisaevalex) made their first contribution in [#1523](https://github.com/agent-of-empires/agent-of-empires/pull/1523)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.9.3...v1.9.4
## [1.9.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.9.3) - 2026-05-27



### Bug Fixes

- **dependabot:** Drop semver-days from non-semver ecosystems in [#1528](https://github.com/agent-of-empires/agent-of-empires/pull/1528) by [@njbrake](https://github.com/njbrake) ([`94eb6a3`](https://github.com/agent-of-empires/agent-of-empires/commit/94eb6a3c1decf2c0023938e14d126af86986efb1))


### Features

- Relocate update checker and install scripts to new repo URL (3/4) in [#1505](https://github.com/agent-of-empires/agent-of-empires/pull/1505) by [@njbrake](https://github.com/njbrake) ([`365ce6a`](https://github.com/agent-of-empires/agent-of-empires/commit/365ce6ad4e470aa295571bf0832ce36568032d9d))
- Relocate sandbox image to ghcr.io/agent-of-empires namespace in [#1506](https://github.com/agent-of-empires/agent-of-empires/pull/1506) by [@njbrake](https://github.com/njbrake) ([`a19a074`](https://github.com/agent-of-empires/agent-of-empires/commit/a19a07431e243fbee78bd622bf346c3ac7ad2cfc))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.9.2...v1.9.3
## [1.9.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.9.2) - 2026-05-26



### Bug Fixes

- **tui:** Keep live-mode entry frame from rendering shifted up in [#1521](https://github.com/agent-of-empires/agent-of-empires/pull/1521) by [@njbrake](https://github.com/njbrake) ([`6bf747c`](https://github.com/agent-of-empires/agent-of-empires/commit/6bf747cdad18481cc8d0b885e64e58ec5fea7c46))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.9.1...v1.9.2
## [1.9.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.9.1) - 2026-05-26



### Bug Fixes

- Reconcile completed Codex hook prompts in [#1488](https://github.com/agent-of-empires/agent-of-empires/pull/1488) by [@microHoffman](https://github.com/microHoffman) ([`53112ad`](https://github.com/agent-of-empires/agent-of-empires/commit/53112adcb74f515268043342ddda9539f47c75d7))
- **tests:** De-flake cockpit live specs with expect.poll backoff in [#1494](https://github.com/agent-of-empires/agent-of-empires/pull/1494) by [@njbrake](https://github.com/njbrake) ([`dd9f0f7`](https://github.com/agent-of-empires/agent-of-empires/commit/dd9f0f7d7c5631f482172f2693549660cc21c4a3))
- **tui:** Clear hover highlight on keyboard nav in [#1497](https://github.com/agent-of-empires/agent-of-empires/pull/1497) by [@BTForIT](https://github.com/BTForIT) ([`125cc62`](https://github.com/agent-of-empires/agent-of-empires/commit/125cc623faebc9baeb548ce2b6d2ed82679f0390))
- **tmux:** Detect cursor and antigravity activity in [#1479](https://github.com/agent-of-empires/agent-of-empires/pull/1479) by [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) ([`507360a`](https://github.com/agent-of-empires/agent-of-empires/commit/507360a21aa44f82b64799d06b8bb11b656c1db3))
- **tui:** Keep live-send preview alive past a single capture failure in [#1501](https://github.com/agent-of-empires/agent-of-empires/pull/1501) by [@njbrake](https://github.com/njbrake) ([`6f85c78`](https://github.com/agent-of-empires/agent-of-empires/commit/6f85c780581743c71f78de86207bc3b9faf816f9))
- **web:** Allow SPA bootstrap session routes in [#1489](https://github.com/agent-of-empires/agent-of-empires/pull/1489) by [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) ([`6cbf7fe`](https://github.com/agent-of-empires/agent-of-empires/commit/6cbf7fe5d4dcb253ce94ee100e2496fcb5b7f000))
- **web:** Keep live terminal resize stable in [#1487](https://github.com/agent-of-empires/agent-of-empires/pull/1487) by [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) ([`365c63c`](https://github.com/agent-of-empires/agent-of-empires/commit/365c63cc16a2ab4be73437c32c21d2ec626d41ef))
- **session:** Force color for codex launches in [#1478](https://github.com/agent-of-empires/agent-of-empires/pull/1478) by [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) ([`2ab9910`](https://github.com/agent-of-empires/agent-of-empires/commit/2ab9910fc724f5961237408a621a39824b5cadda))
- **tui:** Right-pad row tag to mode-max width so activity column stays stable in [#1460](https://github.com/agent-of-empires/agent-of-empires/pull/1460) by [@BTForIT](https://github.com/BTForIT) ([`5a4b7eb`](https://github.com/agent-of-empires/agent-of-empires/commit/5a4b7eb905ef3a9274a927d84fbc2502293efa4c))
- **tui:** Remove clipboard tests that leak xclip/wl-copy daemons in [#1518](https://github.com/agent-of-empires/agent-of-empires/pull/1518) by [@njbrake](https://github.com/njbrake) ([`4de1292`](https://github.com/agent-of-empires/agent-of-empires/commit/4de1292044ed1b4a72e0d816d31fcb0a34f5d6bf))


### Features

- **tui:** Opt-in live-send as default attach for new sessions in [#1486](https://github.com/agent-of-empires/agent-of-empires/pull/1486) by [@njbrake](https://github.com/njbrake) ([`b70d6f0`](https://github.com/agent-of-empires/agent-of-empires/commit/b70d6f09e0de371e33b0dba8e26ff4eb4e3504fa))
- **tui:** Click-to-live + attach-mode setting + settings reorg in [#1493](https://github.com/agent-of-empires/agent-of-empires/pull/1493) by [@njbrake](https://github.com/njbrake) ([`3b62036`](https://github.com/agent-of-empires/agent-of-empires/commit/3b6203681352018ba66b93425a8449f22a3862a8))
- **tui:** Drag-to-select-and-copy in live mode + multi-line paste in [#1502](https://github.com/agent-of-empires/agent-of-empires/pull/1502) by [@njbrake](https://github.com/njbrake) ([`9f84b26`](https://github.com/agent-of-empires/agent-of-empires/commit/9f84b2691d65dc475aa9ed44e1950bfddb252c37))
- **tui:** Replace g/o cycle bindings with modal pickers in [#1508](https://github.com/agent-of-empires/agent-of-empires/pull/1508) by [@njbrake](https://github.com/njbrake) ([`b740428`](https://github.com/agent-of-empires/agent-of-empires/commit/b740428fd2519f693f5aaf466ce61d73bbd80d19))
- **tui:** Configurable single-click action on session rows in [#1520](https://github.com/agent-of-empires/agent-of-empires/pull/1520) by [@njbrake](https://github.com/njbrake) ([`aca2fab`](https://github.com/agent-of-empires/agent-of-empires/commit/aca2fabaccc0372c6c3bfd4dd131b321db01323f))


### Performance

- **tmux:** Route live-send preview captures through a long-lived tmux -C client in [#1490](https://github.com/agent-of-empires/agent-of-empires/pull/1490) by [@njbrake](https://github.com/njbrake) ([`be9df3e`](https://github.com/agent-of-empires/agent-of-empires/commit/be9df3e41636c3ec4dcd6020777cdfba3abe634a))
- **tui:** Split-render preview on live-send %output wakes in [#1495](https://github.com/agent-of-empires/agent-of-empires/pull/1495) by [@njbrake](https://github.com/njbrake) ([`7f07de6`](https://github.com/agent-of-empires/agent-of-empires/commit/7f07de66ecc3831281bc511af24898a07b944d47))
- **tui:** Rework live-send dispatch for reliability and lower latency in [#1519](https://github.com/agent-of-empires/agent-of-empires/pull/1519) by [@njbrake](https://github.com/njbrake) ([`adfc6fc`](https://github.com/agent-of-empires/agent-of-empires/commit/adfc6fc9418c2619b8feb21a4cdb11a84979c57c))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.9.0...v1.9.1
## [1.9.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.9.0) - 2026-05-25



### Bug Fixes

- **ci:** Switch nix-npm-hash bot to PR flow + validate hash on PRs in [#1420](https://github.com/agent-of-empires/agent-of-empires/pull/1420) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3318b17`](https://github.com/agent-of-empires/agent-of-empires/commit/3318b17888fbd7e401d92e3e188e7d5685971cf1))
- **session:** Cross-process flock around Storage mutators in [#1398](https://github.com/agent-of-empires/agent-of-empires/pull/1398) by [@jerome-benoit](https://github.com/jerome-benoit) ([`b6ecdb4`](https://github.com/agent-of-empires/agent-of-empires/commit/b6ecdb4a59ec3fc7a3ff26ad4fd0c3603fb08a0d))
- **sandbox:** Inject git safe.directory via env vars to fix dubious ownership error in [#1458](https://github.com/agent-of-empires/agent-of-empires/pull/1458) by [@flpdorea](https://github.com/flpdorea) ([`8bba8ee`](https://github.com/agent-of-empires/agent-of-empires/commit/8bba8ee14ab85d088bc6a4319f392f5eeb5be47a))
- **update:** Re-check periodically inside the TUI in [#1473](https://github.com/agent-of-empires/agent-of-empires/pull/1473) by [@njbrake](https://github.com/njbrake) ([`4fe2d8b`](https://github.com/agent-of-empires/agent-of-empires/commit/4fe2d8b7965b7a8ad00dd57f62a066c91e66ef04))
- **hermes:** Implement real pane-based status detection in [#1477](https://github.com/agent-of-empires/agent-of-empires/pull/1477) by [@angelogalanti](https://github.com/angelogalanti) ([`0196150`](https://github.com/agent-of-empires/agent-of-empires/commit/01961509fe93943de59fec217d1385be36c96f47))


### Features

- **web:** Cockpit user-story foundation (mandate + harness + app fixes) in [#1443](https://github.com/agent-of-empires/agent-of-empires/pull/1443) by [@Seluj78](https://github.com/Seluj78) ([`f715abb`](https://github.com/agent-of-empires/agent-of-empires/commit/f715abbc2805fcf28ece4994a1b8ca8f4b0642ab))
- **tui:** Drag list/preview divider, click preview to send, click Yes/No on delete dialog in [#1464](https://github.com/agent-of-empires/agent-of-empires/pull/1464) by [@njbrake](https://github.com/njbrake) ([`210fe21`](https://github.com/agent-of-empires/agent-of-empires/commit/210fe21262a20ea93b41e044568e138e1e9ff8fd))
- **tui:** Live-send mode — Tab to passthrough keystrokes to a session pane in [#1482](https://github.com/agent-of-empires/agent-of-empires/pull/1482) by [@njbrake](https://github.com/njbrake) ([`3ba5337`](https://github.com/agent-of-empires/agent-of-empires/commit/3ba533719115c005a394dfd4ab8054c206ad3c69))


### Other

- Avoid false stale-shell error transitions in [#1433](https://github.com/agent-of-empires/agent-of-empires/pull/1433) by [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) ([`ed8d5ea`](https://github.com/agent-of-empires/agent-of-empires/commit/ed8d5ea84354737e6f536c994a1837b833462774))



### New Contributors

- [@angelogalanti](https://github.com/angelogalanti) made their first contribution in [#1477](https://github.com/agent-of-empires/agent-of-empires/pull/1477)
- [@flpdorea](https://github.com/flpdorea) made their first contribution in [#1458](https://github.com/agent-of-empires/agent-of-empires/pull/1458)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.8.1...v1.9.0
## [1.8.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.8.1) - 2026-05-22



### Bug Fixes

- **ci:** Restore contributor attribution in release notes in [#1422](https://github.com/agent-of-empires/agent-of-empires/pull/1422) by [@Seluj78](https://github.com/Seluj78) ([`e58dcbc`](https://github.com/agent-of-empires/agent-of-empires/commit/e58dcbcc0d4b7049d05f0bd553b6630f1ea2384a))
- **tui:** Render git-cliff release notes cleanly in "What's New" popup in [#1423](https://github.com/agent-of-empires/agent-of-empires/pull/1423) by [@njbrake](https://github.com/njbrake) ([`fa629c7`](https://github.com/agent-of-empires/agent-of-empires/commit/fa629c7916510bbda1533c7fe5fe9c99b9eeac3a))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.8.0...v1.8.1
## [1.8.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.8.0) - 2026-05-22



### Bug Fixes

- **test:** De-flake live ensure-session-restart status check in [#1249](https://github.com/agent-of-empires/agent-of-empires/pull/1249) by [@Seluj78](https://github.com/Seluj78) ([`39d4b40`](https://github.com/agent-of-empires/agent-of-empires/commit/39d4b40b2ba5a886c4d9b9cff52644580aa3fc9c))
- **sandbox:** Propagate env to ACP terminal/create + surface missing-host-var warnings in [#1253](https://github.com/agent-of-empires/agent-of-empires/pull/1253) by [@njbrake](https://github.com/njbrake) ([`8bc31da`](https://github.com/agent-of-empires/agent-of-empires/commit/8bc31da2bed0c0eccf3edd6aa20699559d6f2d8e))
- **session:** Defense in depth for resume-fallback cascade races in [#1250](https://github.com/agent-of-empires/agent-of-empires/pull/1250) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3b8756c`](https://github.com/agent-of-empires/agent-of-empires/commit/3b8756ca4516d823a44a5ac830f7143a2ca6c521))
- **session:** Per-profile in-process lock around Storage in [#1257](https://github.com/agent-of-empires/agent-of-empires/pull/1257) by [@jerome-benoit](https://github.com/jerome-benoit) ([`2dd3442`](https://github.com/agent-of-empires/agent-of-empires/commit/2dd3442555b5532ef7176988bb36488ee8328290))
- **sandbox:** Silence false-positive env warnings for terminal defaults in [#1268](https://github.com/agent-of-empires/agent-of-empires/pull/1268) by [@njbrake](https://github.com/njbrake) ([`466b448`](https://github.com/agent-of-empires/agent-of-empires/commit/466b448b48063a8059387496108e72f93bd374ee))
- **cockpit:** Keep Escape from cancelling the active turn in [#1280](https://github.com/agent-of-empires/agent-of-empires/pull/1280) by [@Seluj78](https://github.com/Seluj78) ([`1591df6`](https://github.com/agent-of-empires/agent-of-empires/commit/1591df6f4cf0958b23c07cdc862b8264641c2804))
- **sandbox:** Bundle cockpit ACP adapters in sandbox image in [#1278](https://github.com/agent-of-empires/agent-of-empires/pull/1278) by [@Seluj78](https://github.com/Seluj78) ([`8ef73a7`](https://github.com/agent-of-empires/agent-of-empires/commit/8ef73a725b57ed02758ecac2afd5655ab0d254ef))
- **recovery:** Skip startup recovery on tmux probe failure in [#1276](https://github.com/agent-of-empires/agent-of-empires/pull/1276) by [@jerome-benoit](https://github.com/jerome-benoit) ([`26ea2ce`](https://github.com/agent-of-empires/agent-of-empires/commit/26ea2ce7e814af84b7927479c2f4d94f57bb9fe8))
- **cockpit:** Drain stdout, stderr, and wait concurrently in terminal_handler in [#1283](https://github.com/agent-of-empires/agent-of-empires/pull/1283) by [@jerome-benoit](https://github.com/jerome-benoit) ([`9a71416`](https://github.com/agent-of-empires/agent-of-empires/commit/9a7141684eb6998187c1d59630a200567284c959))
- **cockpit:** Suppress force-end-turn while a tool is in flight in [#1279](https://github.com/agent-of-empires/agent-of-empires/pull/1279) by [@Seluj78](https://github.com/Seluj78) ([`a30c9d5`](https://github.com/agent-of-empires/agent-of-empires/commit/a30c9d5eefecbd502720e5edd5dc87e1ffabad7f))
- **server:** Run read-only check before body validation on mutating POST/PATCH in [#1258](https://github.com/agent-of-empires/agent-of-empires/pull/1258) by [@Seluj78](https://github.com/Seluj78) ([`30e0d6b`](https://github.com/agent-of-empires/agent-of-empires/commit/30e0d6b3b3a50615676534964fe81049da946157))
- **server:** Respect state.shutdown in background cleanup loops in [#1289](https://github.com/agent-of-empires/agent-of-empires/pull/1289) by [@jerome-benoit](https://github.com/jerome-benoit) ([`244899c`](https://github.com/agent-of-empires/agent-of-empires/commit/244899c516a7575d785977a8729f62f049309ee8))
- **server:** Drop tunnel child guard before restart_tunnel + select on cancel in [#1290](https://github.com/agent-of-empires/agent-of-empires/pull/1290) by [@jerome-benoit](https://github.com/jerome-benoit) ([`2fc541a`](https://github.com/agent-of-empires/agent-of-empires/commit/2fc541ae959d3b5d01e406478b9ecabc45298c16))
- **server:** Push wake fire respects SEND_CONCURRENCY semaphore in [#1294](https://github.com/agent-of-empires/agent-of-empires/pull/1294) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3663f1e`](https://github.com/agent-of-empires/agent-of-empires/commit/3663f1e05c9a46675ef584a822b19018c59436d5))
- **web:** Revive LoginPage live spec, stop /api/login 401 token-screen swap in [#1302](https://github.com/agent-of-empires/agent-of-empires/pull/1302) by [@Seluj78](https://github.com/Seluj78) ([`8c3dfd4`](https://github.com/agent-of-empires/agent-of-empires/commit/8c3dfd425c4f2c5a7f1af8ad9f0162d495331d21))
- **server:** Use MissedTickBehavior::Skip for cleanup intervals + unify CancellationToken import in [#1312](https://github.com/agent-of-empires/agent-of-empires/pull/1312) by [@jerome-benoit](https://github.com/jerome-benoit) ([`f72304f`](https://github.com/agent-of-empires/agent-of-empires/commit/f72304fb4cd53948a2a276158467ef40b54de216))
- **cockpit:** Warn on blocking-task JoinError instead of silent fallback in [#1314](https://github.com/agent-of-empires/agent-of-empires/pull/1314) by [@jerome-benoit](https://github.com/jerome-benoit) ([`410de2c`](https://github.com/agent-of-empires/agent-of-empires/commit/410de2c217c5e3c2f23cb7b19f4590bff258d4cb))
- **cockpit:** Extract spawn_blocking_fs helper, drop fs handler clones in [#1315](https://github.com/agent-of-empires/agent-of-empires/pull/1315) by [@jerome-benoit](https://github.com/jerome-benoit) ([`a9f3eae`](https://github.com/agent-of-empires/agent-of-empires/commit/a9f3eaeb7eb7f601776bfa6a3d5b9fba682955f9))
- **cockpit/ws:** Restore drop-cancels-reader semantics + drop mut from shutdown in [#1318](https://github.com/agent-of-empires/agent-of-empires/pull/1318) by [@jerome-benoit](https://github.com/jerome-benoit) ([`a9718ab`](https://github.com/agent-of-empires/agent-of-empires/commit/a9718ab3ec159d23129230ef494b7474c8f7cb88))
- **cockpit:** Drop stale 50ms doc + bump notify regression test timeout in [#1320](https://github.com/agent-of-empires/agent-of-empires/pull/1320) by [@jerome-benoit](https://github.com/jerome-benoit) ([`b7bfec0`](https://github.com/agent-of-empires/agent-of-empires/commit/b7bfec03720db319d3ae2477b570e410319edb3d))
- **cockpit:** Close attach-vs-shutdown race + restore test rustdocs (#1284 follow-ups) in [#1308](https://github.com/agent-of-empires/agent-of-empires/pull/1308) by [@jerome-benoit](https://github.com/jerome-benoit) ([`e510b74`](https://github.com/agent-of-empires/agent-of-empires/commit/e510b746e79533535e9eb73ced59ca8f803da292))
- **cockpit:** Assert exit_code in concurrent-drain test and document lossy decode in [#1304](https://github.com/agent-of-empires/agent-of-empires/pull/1304) by [@jerome-benoit](https://github.com/jerome-benoit) ([`a8386db`](https://github.com/agent-of-empires/agent-of-empires/commit/a8386db36f8892bdf1f7442fce3e8010967ad48e))
- **cockpit:** Silent-orphan watchdog for adapter wedges in [#1248](https://github.com/agent-of-empires/agent-of-empires/pull/1248) by [@Seluj78](https://github.com/Seluj78) ([`fe6b95e`](https://github.com/agent-of-empires/agent-of-empires/commit/fe6b95e95cc5183da733e87ec6d993e6c7e91dfa))
- **hooks:** Accept "error" in status legend file → Status::Error in [#1326](https://github.com/agent-of-empires/agent-of-empires/pull/1326) by [@BTForIT](https://github.com/BTForIT) ([`2f56e21`](https://github.com/agent-of-empires/agent-of-empires/commit/2f56e214109927ddde26d34d97544fa2afae2530))
- **session:** Resolve repo config from main repo for worktree sessions in [#1329](https://github.com/agent-of-empires/agent-of-empires/pull/1329) by [@weedgrease](https://github.com/weedgrease) ([`df50ed9`](https://github.com/agent-of-empires/agent-of-empires/commit/df50ed9c1735ccd8079896c335aa2a64037761b0))
- **ci,tests:** Unbreak main test suite + upload vitest coverage on failure in [#1342](https://github.com/agent-of-empires/agent-of-empires/pull/1342) by [@Seluj78](https://github.com/Seluj78) ([`8699fa0`](https://github.com/agent-of-empires/agent-of-empires/commit/8699fa0cfe08954a2b4398b19cbf0761ff562a9a))
- **tests/live:** Poll for cockpit supervisor readiness instead of fixed sleep in [#1353](https://github.com/agent-of-empires/agent-of-empires/pull/1353) by [@njbrake](https://github.com/njbrake) ([`1e1bacb`](https://github.com/agent-of-empires/agent-of-empires/commit/1e1bacbb8ace8880c66c84767ae39ac56984d4f1))
- **web:** Prevent QuotaExceeded crash and harden localStorage writes in [#1348](https://github.com/agent-of-empires/agent-of-empires/pull/1348) by [@Seluj78](https://github.com/Seluj78) ([`9cee126`](https://github.com/agent-of-empires/agent-of-empires/commit/9cee126b6407538210f5015c50339088b9097e13))
- **tui:** Keep wheel scroll inside the pane the cursor is over in [#1367](https://github.com/agent-of-empires/agent-of-empires/pull/1367) by [@njbrake](https://github.com/njbrake) ([`323c2d6`](https://github.com/agent-of-empires/agent-of-empires/commit/323c2d602628163880f4cbcfa396736a6f793c4c))
- **tui:** Stop screen flash on Ctrl+x and drop favorite/archive toasts in [#1369](https://github.com/agent-of-empires/agent-of-empires/pull/1369) by [@njbrake](https://github.com/njbrake) ([`246dcf3`](https://github.com/agent-of-empires/agent-of-empires/commit/246dcf38bd4ec10bc422062932083ada15c66165))
- **tui:** Selected row keeps status color when contrast clears 3:1 in [#1376](https://github.com/agent-of-empires/agent-of-empires/pull/1376) by [@njbrake](https://github.com/njbrake) ([`22db953`](https://github.com/agent-of-empires/agent-of-empires/commit/22db9535d07a97ad7fbfc4b9338f2f6198ff0222))
- **session/recovery:** Skip archived/snoozed rows in startup recovery in [#1391](https://github.com/agent-of-empires/agent-of-empires/pull/1391) by [@njbrake](https://github.com/njbrake) ([`46196a2`](https://github.com/agent-of-empires/agent-of-empires/commit/46196a2cffaa21c5703f1788e6e842caff631532))
- **web/diff,server/csp:** Restore WASM-compile CSP so Shiki works; defense-in-depth for invisible diff text in [#1355](https://github.com/agent-of-empires/agent-of-empires/pull/1355) by [@Seluj78](https://github.com/Seluj78) ([`7b77d02`](https://github.com/agent-of-empires/agent-of-empires/commit/7b77d02e8b127edd72c475f803daeb163f09dca1))
- **tui:** Help overlay advertised stale H/L resize binding in [#1393](https://github.com/agent-of-empires/agent-of-empires/pull/1393) by [@njbrake](https://github.com/njbrake) ([`ac437a6`](https://github.com/agent-of-empires/agent-of-empires/commit/ac437a6b785d14699520c7fb17138a045c26aa41))
- Force color for Antigravity launches in [#1382](https://github.com/agent-of-empires/agent-of-empires/pull/1382) by [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) ([`e2c9a02`](https://github.com/agent-of-empires/agent-of-empires/commit/e2c9a02f6d1b80d7557bf6f77dec40ecd154897d))
- **cockpit:** Suppress silent-orphan watchdog during Claude SDK async-agent waits in [#1364](https://github.com/agent-of-empires/agent-of-empires/pull/1364) by [@Seluj78](https://github.com/Seluj78) ([`7cf82a3`](https://github.com/agent-of-empires/agent-of-empires/commit/7cf82a34b5bb49a9e4583bb55a96ebb9ab34bcfa))
- **hooks:** Make status hook tolerant + drop fragile orphan sweep in [#1394](https://github.com/agent-of-empires/agent-of-empires/pull/1394) by [@njbrake](https://github.com/njbrake) ([`9b6efae`](https://github.com/agent-of-empires/agent-of-empires/commit/9b6efaebfc360b85186b1071778ea999c4227836))
- **cockpit:** Rebase session cost on /clear and /compact boundaries in [#1374](https://github.com/agent-of-empires/agent-of-empires/pull/1374) by [@Seluj78](https://github.com/Seluj78) ([`8258420`](https://github.com/agent-of-empires/agent-of-empires/commit/8258420ff180494e962885e656daeed40b120adb))
- **web:** Gate session route on first sessions fetch in [#1375](https://github.com/agent-of-empires/agent-of-empires/pull/1375) by [@Seluj78](https://github.com/Seluj78) ([`f9185ac`](https://github.com/agent-of-empires/agent-of-empires/commit/f9185acd3b2831e3695534bdadcf7baba21c2c2e))
- **cockpit/web:** Standalone /clear in combined-mode drain (#1356) in [#1378](https://github.com/agent-of-empires/agent-of-empires/pull/1378) by [@Seluj78](https://github.com/Seluj78) ([`9b41265`](https://github.com/agent-of-empires/agent-of-empires/commit/9b412653b4106f61e0cfe626d09b5327c81d18b2))
- **cockpit:** Queue and auto-send composer message when session inactive in [#1379](https://github.com/agent-of-empires/agent-of-empires/pull/1379) by [@Seluj78](https://github.com/Seluj78) ([`2727840`](https://github.com/agent-of-empires/agent-of-empires/commit/272784096ecf31743dba33572149de0170d1b499))
- **web:** Cockpit composer drafts lose tail keystrokes on refresh + orphan keys never pruned in [#1380](https://github.com/agent-of-empires/agent-of-empires/pull/1380) by [@Seluj78](https://github.com/Seluj78) ([`002a823`](https://github.com/agent-of-empires/agent-of-empires/commit/002a823f2cb63cd6d1c7a0505e83184225411a55))
- **tui:** Accept uppercase Q to close help in strict mode in [#1412](https://github.com/agent-of-empires/agent-of-empires/pull/1412) by [@njbrake](https://github.com/njbrake) ([`fb405d0`](https://github.com/agent-of-empires/agent-of-empires/commit/fb405d08e68147623a04c5bf24cd53dfc917d4cc))
- **tui:** Collapse E/F5 help row, restore strict-mode h and Ctrl+G in [#1409](https://github.com/agent-of-empires/agent-of-empires/pull/1409) by [@njbrake](https://github.com/njbrake) ([`2c57654`](https://github.com/agent-of-empires/agent-of-empires/commit/2c57654a8da833cca80e977b626fa7b81bc015fe))
- **test:** De-flake recovery_lock test by removing env-var dependency in [#1413](https://github.com/agent-of-empires/agent-of-empires/pull/1413) by [@njbrake](https://github.com/njbrake) ([`07bf0c2`](https://github.com/agent-of-empires/agent-of-empires/commit/07bf0c2a6391e705b046d14f7916f50daeabbe79))
- **tui:** Honor project grouping under Attention sort in [#1414](https://github.com/agent-of-empires/agent-of-empires/pull/1414) by [@njbrake](https://github.com/njbrake) ([`a65b379`](https://github.com/agent-of-empires/agent-of-empires/commit/a65b379fee10361120e1148e0cf5d5f9733a6085))
- **web:** Bump @assistant-ui to pick up tap out-of-bounds fix in [#1400](https://github.com/agent-of-empires/agent-of-empires/pull/1400) by [@Seluj78](https://github.com/Seluj78) ([`5e001fe`](https://github.com/agent-of-empires/agent-of-empires/commit/5e001fea3075df017b4687b334d0e7e3c3765fcd))
- Let directory browser load more entries in [#1399](https://github.com/agent-of-empires/agent-of-empires/pull/1399) by [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) ([`14479fa`](https://github.com/agent-of-empires/agent-of-empires/commit/14479fa5e800194f1936e8a16bc882b06a414c47))
- **cockpit:** Silent-orphan watchdog suppression for background Bash + ScheduleWakeup in [#1406](https://github.com/agent-of-empires/agent-of-empires/pull/1406) by [@Seluj78](https://github.com/Seluj78) ([`f6d0905`](https://github.com/agent-of-empires/agent-of-empires/commit/f6d09052698db45221998233dc2c78a7a2a68e93))
- **web/test:** Unmount React trees after each test to stop jsdom-teardown flake in [#1416](https://github.com/agent-of-empires/agent-of-empires/pull/1416) by [@njbrake](https://github.com/njbrake) ([`3b8bbf5`](https://github.com/agent-of-empires/agent-of-empires/commit/3b8bbf56f1292b19223d6cbb414ca56ad5ce7025))


### Features

- Add custom agent creation support for CLI and Web in [#1252](https://github.com/agent-of-empires/agent-of-empires/pull/1252) by [@flyinghail](https://github.com/flyinghail) ([`5e8815c`](https://github.com/agent-of-empires/agent-of-empires/commit/5e8815ce0fe6b82750c4367636f6f0f5d2cee3b7))
- **session:** Startup auto-recovery for missing tmux panes in [#1251](https://github.com/agent-of-empires/agent-of-empires/pull/1251) by [@jerome-benoit](https://github.com/jerome-benoit) ([`999f4e0`](https://github.com/agent-of-empires/agent-of-empires/commit/999f4e04167f4a8bcdc1e0870f2157649f5d564e))
- **web:** Confirm session delete with Enter key in [#1267](https://github.com/agent-of-empires/agent-of-empires/pull/1267) by [@njbrake](https://github.com/njbrake) ([`b5dd15b`](https://github.com/agent-of-empires/agent-of-empires/commit/b5dd15bfd2394422bad410189039a0f8f333ba38))
- **tui:** Surface current sort in list title; drop noisy [all] tag in [#1270](https://github.com/agent-of-empires/agent-of-empires/pull/1270) by [@njbrake](https://github.com/njbrake) ([`1a2469b`](https://github.com/agent-of-empires/agent-of-empires/commit/1a2469b970b578a0fb70bdbe487d1be0331beaf4))
- **web:** Surface debug-vs-release build flavor as topbar DEV badge in [#1272](https://github.com/agent-of-empires/agent-of-empires/pull/1272) by [@njbrake](https://github.com/njbrake) ([`d108a29`](https://github.com/agent-of-empires/agent-of-empires/commit/d108a29d4fa7e2986116cf6f502405ce4b059b24))
- **profile:** Add optional description field surfaced in pickers in [#1274](https://github.com/agent-of-empires/agent-of-empires/pull/1274) by [@njbrake](https://github.com/njbrake) ([`1b3292a`](https://github.com/agent-of-empires/agent-of-empires/commit/1b3292afe7aa5c8874be5df5dca02aaa67092f95))
- **web:** Replace wterm with xterm.js in [#1275](https://github.com/agent-of-empires/agent-of-empires/pull/1275) by [@njbrake](https://github.com/njbrake) ([`45f280d`](https://github.com/agent-of-empires/agent-of-empires/commit/45f280def4f15c89800cae1603ebcb63f524c24e))
- **util:** Add spawn_supervised helper for panic logging + span propagation in [#1293](https://github.com/agent-of-empires/agent-of-empires/pull/1293) by [@jerome-benoit](https://github.com/jerome-benoit) ([`60ae49e`](https://github.com/agent-of-empires/agent-of-empires/commit/60ae49ea28d8c54090a7d723a45bdffda0728189))
- Add status transition command hooks in [#1311](https://github.com/agent-of-empires/agent-of-empires/pull/1311) by [@microHoffman](https://github.com/microHoffman) ([`7458cb5`](https://github.com/agent-of-empires/agent-of-empires/commit/7458cb5b4ff1484cbb86443f67ab6521dc3ac9ab))
- **cockpit:** Rate-limit park and switch-agent recovery (closes #1281, #1282) in [#1300](https://github.com/agent-of-empires/agent-of-empires/pull/1300) by [@Seluj78](https://github.com/Seluj78) ([`ab5f590`](https://github.com/agent-of-empires/agent-of-empires/commit/ab5f590aefdc1a20792da974551e74336c62a7d8))
- **tui:** Attention sort foundation + snooze primitive in [#1084](https://github.com/agent-of-empires/agent-of-empires/pull/1084) by [@BTForIT](https://github.com/BTForIT) ([`1593ec8`](https://github.com/agent-of-empires/agent-of-empires/commit/1593ec81cf5d8c7ded31b99422428bac1b23bf79))
- Favorite session primitive in [#1085](https://github.com/agent-of-empires/agent-of-empires/pull/1085) by [@BTForIT](https://github.com/BTForIT) ([`485ef6e`](https://github.com/agent-of-empires/agent-of-empires/commit/485ef6e6c5ef73c2bfc67056ab9156e4c79141d4))
- Archive primitive (TUI z/Z + CLI session archive/unarchive) in [#1086](https://github.com/agent-of-empires/agent-of-empires/pull/1086) by [@BTForIT](https://github.com/BTForIT) ([`828bbae`](https://github.com/agent-of-empires/agent-of-empires/commit/828bbae9b4664c1fe3fb5b2b03f2614f0b87bf61))
- **send:** Auto-wake archived/snoozed rows + remap status on `aoe send` in [#1087](https://github.com/agent-of-empires/agent-of-empires/pull/1087) by [@BTForIT](https://github.com/BTForIT) ([`2e1a907`](https://github.com/agent-of-empires/agent-of-empires/commit/2e1a90779a0eb038f146465f2e29d513ce45a750))
- Restart-session keybind (e/E/F5) with post-restart wake-up in [#1180](https://github.com/agent-of-empires/agent-of-empires/pull/1180) by [@BTForIT](https://github.com/BTForIT) ([`b0cc124`](https://github.com/agent-of-empires/agent-of-empires/commit/b0cc1249cd7729ad702eb85020c187d0e1042472))
- **tui:** Restart dialog with profile + AI engine pickers in [#1184](https://github.com/agent-of-empires/agent-of-empires/pull/1184) by [@BTForIT](https://github.com/BTForIT) ([`4c755fb`](https://github.com/agent-of-empires/agent-of-empires/commit/4c755fbd2129692d329444950d87d8e85f39f11d))
- **tui:** Per-row profile tag in all-profiles view in [#1244](https://github.com/agent-of-empires/agent-of-empires/pull/1244) by [@BTForIT](https://github.com/BTForIT) ([`245ee33`](https://github.com/agent-of-empires/agent-of-empires/commit/245ee33e27bef5475503df21ddc7c3b5eb4ecc59))
- **hooks:** Expose session env vars to lifecycle hooks in [#1372](https://github.com/agent-of-empires/agent-of-empires/pull/1372) by [@njbrake](https://github.com/njbrake) ([`73c0708`](https://github.com/agent-of-empires/agent-of-empires/commit/73c070805583433d00a9826275e4ad4c815b73ce))
- **session/poller:** Runtime-configurable thread cap via TUI Settings in [#1381](https://github.com/agent-of-empires/agent-of-empires/pull/1381) by [@jerome-benoit](https://github.com/jerome-benoit) ([`ac4a2ad`](https://github.com/agent-of-empires/agent-of-empires/commit/ac4a2ad6c14b23896810c4592e7548bdb74b3d17))
- **tui:** Click + double-click + hover on session list in [#1392](https://github.com/agent-of-empires/agent-of-empires/pull/1392) by [@njbrake](https://github.com/njbrake) ([`cf81bd4`](https://github.com/agent-of-empires/agent-of-empires/commit/cf81bd4b1c5275009b888a4ad656de31ee26d62e))
- **updates:** Rework release cadence + update notification UX in [#1386](https://github.com/agent-of-empires/agent-of-empires/pull/1386) by [@Seluj78](https://github.com/Seluj78) ([`3d83978`](https://github.com/agent-of-empires/agent-of-empires/commit/3d83978caa0b3d923e4481295d9e372f018bd892))
- **tui:** Full-screen multi-column help overlay with scroll in [#1410](https://github.com/agent-of-empires/agent-of-empires/pull/1410) by [@njbrake](https://github.com/njbrake) ([`4ceed86`](https://github.com/agent-of-empires/agent-of-empires/commit/4ceed863f11c6ac42ed410f9232e9d89c18a903f))
- **tui:** Toggle preview info header with i in [#1411](https://github.com/agent-of-empires/agent-of-empires/pull/1411) by [@njbrake](https://github.com/njbrake) ([`1501bf1`](https://github.com/agent-of-empires/agent-of-empires/commit/1501bf1d33b4885712ebb1bb949f4c47f3423f1d))
- Keep web terminals alive behind beta setting in [#1388](https://github.com/agent-of-empires/agent-of-empires/pull/1388) by [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) ([`87e6b24`](https://github.com/agent-of-empires/agent-of-empires/commit/87e6b24e22d2505a8b30cb424cab78889a2dac05))
- **tui:** Group + clean the "What's New" popup in [#1415](https://github.com/agent-of-empires/agent-of-empires/pull/1415) by [@njbrake](https://github.com/njbrake) ([`331105a`](https://github.com/agent-of-empires/agent-of-empires/commit/331105afe35d8aadcf1ae799b7ea1f11b01d5181))
- **ci:** Adopt git-cliff for CHANGELOG.md and release notes in [#1417](https://github.com/agent-of-empires/agent-of-empires/pull/1417) by [@njbrake](https://github.com/njbrake) ([`0137d52`](https://github.com/agent-of-empires/agent-of-empires/commit/0137d52d495809f8765a919bfafa123c4fa7585f))
- Add web project aliases and colors in [#1407](https://github.com/agent-of-empires/agent-of-empires/pull/1407) by [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) ([`91d60b7`](https://github.com/agent-of-empires/agent-of-empires/commit/91d60b769be8053ed8ea37e77c38ed10b68fbfef))
- **cockpit:** Align with claude-agent-acp v0.37.0 (pin, version check, memory_recall, native cancelled) in [#1402](https://github.com/agent-of-empires/agent-of-empires/pull/1402) by [@Seluj78](https://github.com/Seluj78) ([`f9b2529`](https://github.com/agent-of-empires/agent-of-empires/commit/f9b2529387a75e975f8bfce567750c81f523cbfb))


### Other

- Fix web terminal wheel coordinates for fullscreen TUIs in [#1344](https://github.com/agent-of-empires/agent-of-empires/pull/1344) by [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) ([`e6eebd6`](https://github.com/agent-of-empires/agent-of-empires/commit/e6eebd6029ec9bc9f2c5dd27ca4399169e4b78e7))
- Add Antigravity CLI agent support in [#1349](https://github.com/agent-of-empires/agent-of-empires/pull/1349) by [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) ([`2ed20f2`](https://github.com/agent-of-empires/agent-of-empires/commit/2ed20f2f327bfc4a0f92439baf5f1291a0ae0205))
- Update README to encourage stars for AoE project by [@njbrake](https://github.com/njbrake) ([`b6d3df1`](https://github.com/agent-of-empires/agent-of-empires/commit/b6d3df176c1fd3eb3edfcbb02885a85a3265380e))


### Performance

- **cockpit:** Offload fs_handler::handle_read/write to spawn_blocking in [#1292](https://github.com/agent-of-empires/agent-of-empires/pull/1292) by [@jerome-benoit](https://github.com/jerome-benoit) ([`110a3da`](https://github.com/agent-of-empires/agent-of-empires/commit/110a3dace7097e2628e725c529ee7c6d0ff8e1a5))
- **cockpit:** Offload EventStore SQLite to block_in_place + spawn_blocking in [#1291](https://github.com/agent-of-empires/agent-of-empires/pull/1291) by [@jerome-benoit](https://github.com/jerome-benoit) ([`a03b50d`](https://github.com/agent-of-empires/agent-of-empires/commit/a03b50d8ffcb7e62d11d0017ec32b4471ddbf855))
- **web:** Parallelize mocked Playwright suite (5m -> ~1m) in [#1385](https://github.com/agent-of-empires/agent-of-empires/pull/1385) by [@njbrake](https://github.com/njbrake) ([`ebf4182`](https://github.com/agent-of-empires/agent-of-empires/commit/ebf4182576a50040b4b97dbc245effd1a8eb5cf7))



### New Contributors

- [@MovieHolic-Plex](https://github.com/MovieHolic-Plex) made their first contribution in [#1407](https://github.com/agent-of-empires/agent-of-empires/pull/1407)
- [@flyinghail](https://github.com/flyinghail) made their first contribution in [#1252](https://github.com/agent-of-empires/agent-of-empires/pull/1252)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.7.1...v1.8.0
## [1.7.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.7.1) - 2026-05-19



### Bug Fixes

- Tighten codex status detection in [#1125](https://github.com/agent-of-empires/agent-of-empires/pull/1125) by [@microHoffman](https://github.com/microHoffman) ([`0956668`](https://github.com/agent-of-empires/agent-of-empires/commit/095666815fedd8b83487186e7f150c4dfef89c7d))
- **web:** Add interactive-widget=resizes-content to viewport meta in [#1150](https://github.com/agent-of-empires/agent-of-empires/pull/1150) by [@njbrake](https://github.com/njbrake) ([`480a178`](https://github.com/agent-of-empires/agent-of-empires/commit/480a17873a2de1b2ef36f281f46f32de16ac6f33))
- **cockpit:** Collapse composer bottom gap when soft keyboard is open in [#1152](https://github.com/agent-of-empires/agent-of-empires/pull/1152) by [@njbrake](https://github.com/njbrake) ([`b237f95`](https://github.com/agent-of-empires/agent-of-empires/commit/b237f9592fceec07b29e3ab6bf449e33346bfd58))
- **cockpit:** Switch queued-prompt strip from amber to sky palette in [#1153](https://github.com/agent-of-empires/agent-of-empires/pull/1153) by [@njbrake](https://github.com/njbrake) ([`600071f`](https://github.com/agent-of-empires/agent-of-empires/commit/600071f6939a4a0f54bdac360ca17a88c16fdc18))
- **cockpit:** Dispatch InputEvent from toolbar inserts so popover trigger removeOnExecute works in [#1154](https://github.com/agent-of-empires/agent-of-empires/pull/1154) by [@njbrake](https://github.com/njbrake) ([`0fdc04e`](https://github.com/agent-of-empires/agent-of-empires/commit/0fdc04e1e46e24eadcebf8d792637e662bfe3607))
- **cockpit:** Preserve queued prompts on reconnect race in [#1155](https://github.com/agent-of-empires/agent-of-empires/pull/1155) by [@njbrake](https://github.com/njbrake) ([`f6633c6`](https://github.com/agent-of-empires/agent-of-empires/commit/f6633c602870c000e30ce538cd42b3d3692e9c2b))
- **cockpit:** Slow working-spinner verb cycle from 4s to 18s in [#1151](https://github.com/agent-of-empires/agent-of-empires/pull/1151) by [@njbrake](https://github.com/njbrake) ([`427d805`](https://github.com/agent-of-empires/agent-of-empires/commit/427d805d1aa51dbb0e490040197df9068ebe30d4))
- **cockpit:** Derive turnActive from prompt/stop seq counters to survive Stopped race in [#1172](https://github.com/agent-of-empires/agent-of-empires/pull/1172) by [@njbrake](https://github.com/njbrake) ([`b2f26e1`](https://github.com/agent-of-empires/agent-of-empires/commit/b2f26e1b9f80094bcb6b3d3f3a80f8b07325c8d4))
- **wizard:** Seed yoloMode from profile config on mount in [#1156](https://github.com/agent-of-empires/agent-of-empires/pull/1156) by [@njbrake](https://github.com/njbrake) ([`dfb7850`](https://github.com/agent-of-empires/agent-of-empires/commit/dfb7850f81b4323a2245c5d148717a5acf95034a))
- Kill terminal and container terminal tmux sessions on removal in [#1210](https://github.com/agent-of-empires/agent-of-empires/pull/1210) by [@raphaeldavidf](https://github.com/raphaeldavidf) ([`fe987cd`](https://github.com/agent-of-empires/agent-of-empires/commit/fe987cd90c7783a48eed50da5161af0a6d4b9a9d))
- Anchor IME candidate windows to active TUI inputs in [#1202](https://github.com/agent-of-empires/agent-of-empires/pull/1202) by [@raytrun](https://github.com/raytrun) ([`f2a32c6`](https://github.com/agent-of-empires/agent-of-empires/commit/f2a32c6ca6bc7f3b040298e7a666428031c7020a))
- **tui:** Strip ST-terminated OSC sequences so hyperlink text appears in preview in [#1182](https://github.com/agent-of-empires/agent-of-empires/pull/1182) by [@raphaeldavidf](https://github.com/raphaeldavidf) ([`eb502c9`](https://github.com/agent-of-empires/agent-of-empires/commit/eb502c9169cf0a428e9cc50c06c7d3187d697fcc))
- **session:** Use atomic writes for all session/config persistence in [#1208](https://github.com/agent-of-empires/agent-of-empires/pull/1208) by [@raphaeldavidf](https://github.com/raphaeldavidf) ([`9ec7d45`](https://github.com/agent-of-empires/agent-of-empires/commit/9ec7d45320cbb4d81a327a1a366e5e5309106247))
- **tui:** Keep command palette selection visible past viewport in [#1187](https://github.com/agent-of-empires/agent-of-empires/pull/1187) by [@bell-hyun](https://github.com/bell-hyun) ([`3275ba2`](https://github.com/agent-of-empires/agent-of-empires/commit/3275ba2916ec3b1d036ce2e3d251dc777d84d1c2))
- **session:** Resume-fallback cascade for restart/start paths in [#1173](https://github.com/agent-of-empires/agent-of-empires/pull/1173) by [@jerome-benoit](https://github.com/jerome-benoit) ([`1dda0d5`](https://github.com/agent-of-empires/agent-of-empires/commit/1dda0d532a60f1b027cc63ed2e0792848091ed59))
- **web:** Pin sidebar session order to created_at desc, no status reshuffle in [#1171](https://github.com/agent-of-empires/agent-of-empires/pull/1171) by [@njbrake](https://github.com/njbrake) ([`7d782ff`](https://github.com/agent-of-empires/agent-of-empires/commit/7d782ffc9c0f4998d81cdeeb03f7131c94ffc3ae))
- **cockpit:** Exempt loopback from passphrase factor and surface TUI startup errors in [#1190](https://github.com/agent-of-empires/agent-of-empires/pull/1190) by [@Seluj78](https://github.com/Seluj78) ([`c687bab`](https://github.com/agent-of-empires/agent-of-empires/commit/c687bab5c10f49fa3698f59ca400681b4a15a98c))
- **cockpit:** Fire web push and play browser chime on approval requests in [#1191](https://github.com/agent-of-empires/agent-of-empires/pull/1191) by [@Seluj78](https://github.com/Seluj78) ([`5a783bd`](https://github.com/agent-of-empires/agent-of-empires/commit/5a783bddc554faa36c063bfaa414dd1b6c711f9b))
- **cockpit, serve:** Mobile composer polish and push notification origin tracking in [#1194](https://github.com/agent-of-empires/agent-of-empires/pull/1194) by [@Seluj78](https://github.com/Seluj78) ([`0abb8c7`](https://github.com/agent-of-empires/agent-of-empires/commit/0abb8c7fbfac507fccbab0678cd0c8635b074d85))
- **push:** Delay test notification by 3s so user can lock phone in [#1193](https://github.com/agent-of-empires/agent-of-empires/pull/1193) by [@Seluj78](https://github.com/Seluj78) ([`b571468`](https://github.com/agent-of-empires/agent-of-empires/commit/b5714684947f03f301bba605478340d1d750c1a7))
- **cockpit,serve:** Exit on Ctrl-C with open WS, surface dropped prompts, escalate stuck cancels in [#1211](https://github.com/agent-of-empires/agent-of-empires/pull/1211) by [@Seluj78](https://github.com/Seluj78) ([`830a81e`](https://github.com/agent-of-empires/agent-of-empires/commit/830a81e3378c45618bbf85005834a5351626704c))
- Pi install hint → @earendil-works package + correct Pi/Hermes confusion in [#1238](https://github.com/agent-of-empires/agent-of-empires/pull/1238) by [@jerome-benoit](https://github.com/jerome-benoit) ([`deb666c`](https://github.com/agent-of-empires/agent-of-empires/commit/deb666c9a4ac3e4bb1ad5d38f491d3df042a60c0))


### Features

- **logging:** Consolidate sink + rotation under logging in [#1127](https://github.com/agent-of-empires/agent-of-empires/pull/1127) by [@Seluj78](https://github.com/Seluj78) ([`a806e6f`](https://github.com/agent-of-empires/agent-of-empires/commit/a806e6f80d3fd85df1a9aa71a1ee8100a37336ed))
- **cockpit:** Comment on diff + more polishing fixes in [#1122](https://github.com/agent-of-empires/agent-of-empires/pull/1122) by [@Seluj78](https://github.com/Seluj78) ([`6b65255`](https://github.com/agent-of-empires/agent-of-empires/commit/6b65255191fa0f8663bab012d0f5d7e52e7f2dc6))
- **auth:** Keep bound devices signed in across token rotation in [#1167](https://github.com/agent-of-empires/agent-of-empires/pull/1167) by [@njbrake](https://github.com/njbrake) ([`1e3a0a0`](https://github.com/agent-of-empires/agent-of-empires/commit/1e3a0a01e78dbe89848ea31ec113d0e509349812))
- **serve:** Add --auth=<mode> selector and --behind-proxy for reverse-proxy deployments in [#1162](https://github.com/agent-of-empires/agent-of-empires/pull/1162) by [@Seluj78](https://github.com/Seluj78) ([`6507ca3`](https://github.com/agent-of-empires/agent-of-empires/commit/6507ca31cd01f33441d4dc362a9867061dd566fb))
- **cockpit:** Honor sandbox mode in cockpit sessions in [#1161](https://github.com/agent-of-empires/agent-of-empires/pull/1161) by [@Seluj78](https://github.com/Seluj78) ([`c003053`](https://github.com/agent-of-empires/agent-of-empires/commit/c003053ae613e168afc56f90e88a996a42d45619))
- **logging:** Comprehensive coverage + frontend forwarding pipeline in [#1179](https://github.com/agent-of-empires/agent-of-empires/pull/1179) by [@Seluj78](https://github.com/Seluj78) ([`e692ec8`](https://github.com/agent-of-empires/agent-of-empires/commit/e692ec871a8ec4306597e6ef129565e2b1a14814))
- Add configurable tool sessions (lazygit, yazi, etc.) in [#1204](https://github.com/agent-of-empires/agent-of-empires/pull/1204) by [@raphaeldavidf](https://github.com/raphaeldavidf) ([`6be67b5`](https://github.com/agent-of-empires/agent-of-empires/commit/6be67b5a4cfbb06b43074ab2ca46c5d50810dd05))
- **theme:** Web dashboard runtime palette swap in [#1197](https://github.com/agent-of-empires/agent-of-empires/pull/1197) by [@Seluj78](https://github.com/Seluj78) ([`9b5426b`](https://github.com/agent-of-empires/agent-of-empires/commit/9b5426b8fd063da082a0bc8883f038c0cadbb470))
- **cockpit:** Per-agent profile abstraction for codex/opencode/gemini parity in [#1192](https://github.com/agent-of-empires/agent-of-empires/pull/1192) by [@Seluj78](https://github.com/Seluj78) ([`8e73d0a`](https://github.com/agent-of-empires/agent-of-empires/commit/8e73d0ac5af55a9ae8527f7c101d7e43357f9a18))
- **cockpit:** Surface set_mode rejection, fold tall queued-prompts strip in [#1236](https://github.com/agent-of-empires/agent-of-empires/pull/1236) by [@Seluj78](https://github.com/Seluj78) ([`212af18`](https://github.com/agent-of-empires/agent-of-empires/commit/212af1894e7a83898f98a4794dee336f49634cf3))
- **theme:** Add Material Deep Ocean builtin in [#1241](https://github.com/agent-of-empires/agent-of-empires/pull/1241) by [@Seluj78](https://github.com/Seluj78) ([`2850418`](https://github.com/agent-of-empires/agent-of-empires/commit/285041843b6c9bd8557ed2d39e5bcca4cbc817c1))
- **theme:** Split default and empire into two distinct builtins in [#1239](https://github.com/agent-of-empires/agent-of-empires/pull/1239) by [@Seluj78](https://github.com/Seluj78) ([`24a1eb9`](https://github.com/agent-of-empires/agent-of-empires/commit/24a1eb95bbafcc87da3ca0d1fdccd0eb2f1792c4))


### Other

- Cockpit in the TUI (native ratatui view + CLI verbs + cross-machine) in [#1114](https://github.com/agent-of-empires/agent-of-empires/pull/1114) by [@Seluj78](https://github.com/Seluj78) ([`945e431`](https://github.com/agent-of-empires/agent-of-empires/commit/945e431a64afb98e69b2b96116b1b4dbcd0703a7))
- Cockpit polishing 5: WorkerHandle leak, approval recovery, stuck spinners, viewport/banner/spinner polish in [#1115](https://github.com/agent-of-empires/agent-of-empires/pull/1115) by [@Seluj78](https://github.com/Seluj78) ([`cf42eaa`](https://github.com/agent-of-empires/agent-of-empires/commit/cf42eaabec181d1503f0b239c1f9a14cec8ba718))
- Cockpit polishing 7: state persistence, WS auto-reconnect, mobile Enter, /clear palette, device binding in [#1137](https://github.com/agent-of-empires/agent-of-empires/pull/1137) by [@Seluj78](https://github.com/Seluj78) ([`7993c22`](https://github.com/agent-of-empires/agent-of-empires/commit/7993c22467a1ab0ad05a19a90510c0b6a6bbc719))
- Add Codex hook-based status detection in [#1141](https://github.com/agent-of-empires/agent-of-empires/pull/1141) by [@microHoffman](https://github.com/microHoffman) ([`e1890cb`](https://github.com/agent-of-empires/agent-of-empires/commit/e1890cb5793e190a806d6fbbf0006ca7d767aa83))



### New Contributors

- [@microHoffman](https://github.com/microHoffman) made their first contribution in [#1141](https://github.com/agent-of-empires/agent-of-empires/pull/1141)
- [@raphaeldavidf](https://github.com/raphaeldavidf) made their first contribution in [#1204](https://github.com/agent-of-empires/agent-of-empires/pull/1204)
- [@bell-hyun](https://github.com/bell-hyun) made their first contribution in [#1187](https://github.com/agent-of-empires/agent-of-empires/pull/1187)
- [@raytrun](https://github.com/raytrun) made their first contribution in [#1202](https://github.com/agent-of-empires/agent-of-empires/pull/1202)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.7.0...v1.7.1
## [1.7.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.7.0) - 2026-05-14



### Bug Fixes

- **deletion:** Tear down tmux + container before host worktree in [#1023](https://github.com/agent-of-empires/agent-of-empires/pull/1023) by [@njbrake](https://github.com/njbrake) ([`14c9529`](https://github.com/agent-of-empires/agent-of-empires/commit/14c9529730795ec54b14e948355fb5201ed305e8))
- **deletion:** Restore dirty-worktree check + handle anonymous-volume mount-point cruft in [#1066](https://github.com/agent-of-empires/agent-of-empires/pull/1066) by [@njbrake](https://github.com/njbrake) ([`31cd0b2`](https://github.com/agent-of-empires/agent-of-empires/commit/31cd0b2174f08b7756a85f5f6392a0e0a8bf3a27))
- Copy pi agent config directory into sandbox in [#1069](https://github.com/agent-of-empires/agent-of-empires/pull/1069) by [@njbrake](https://github.com/njbrake) ([`1348038`](https://github.com/agent-of-empires/agent-of-empires/commit/1348038c51958f2d32555e22fa44ff728981be95))
- **status:** Detect codex request_user_input as Waiting in [#1121](https://github.com/agent-of-empires/agent-of-empires/pull/1121) by [@Seluj78](https://github.com/Seluj78) ([`9cc88b8`](https://github.com/agent-of-empires/agent-of-empires/commit/9cc88b80340527966ad842a0a40277455b8a1deb))
- **tui:** Surface restart errors in attach via status toast in [#1079](https://github.com/agent-of-empires/agent-of-empires/pull/1079) by [@BTForIT](https://github.com/BTForIT) ([`b8f7af6`](https://github.com/agent-of-empires/agent-of-empires/commit/b8f7af6dfd05bb75658db6233064815d1f2dfaeb))
- **tui:** Voice/paste consolidated — routing, burst, archive-respect, \r normalize in [#1081](https://github.com/agent-of-empires/agent-of-empires/pull/1081) by [@BTForIT](https://github.com/BTForIT) ([`61f5bc9`](https://github.com/agent-of-empires/agent-of-empires/commit/61f5bc9a2c656dd18216970893ba5bf83495e394))


### Features

- **tui:** Ctrl+U/Ctrl+K line-edit + Ctrl+P restore in send-message in [#1053](https://github.com/agent-of-empires/agent-of-empires/pull/1053) by [@njbrake](https://github.com/njbrake) ([`623496d`](https://github.com/agent-of-empires/agent-of-empires/commit/623496d6112f90bff6d6e663986582e465e727b1))
- **cockpit:** Persist ACP workers across `aoe serve` restart (#1037) in [#1045](https://github.com/agent-of-empires/agent-of-empires/pull/1045) by [@Seluj78](https://github.com/Seluj78) ([`07da57a`](https://github.com/agent-of-empires/agent-of-empires/commit/07da57a7ccd49f93a8ee5092ca4bed8055935766))
- Add Rosé Pine built-in theme in [#1015](https://github.com/agent-of-empires/agent-of-empires/pull/1015) by [@jerome-benoit](https://github.com/jerome-benoit) ([`d742694`](https://github.com/agent-of-empires/agent-of-empires/commit/d7426946d0c17fd383e115f4c3549672beefb85e))
- **send:** Respawn dead panes and start stopped sessions before send in [#1078](https://github.com/agent-of-empires/agent-of-empires/pull/1078) by [@BTForIT](https://github.com/BTForIT) ([`dd4224f`](https://github.com/agent-of-empires/agent-of-empires/commit/dd4224f9fa6aacc4613acc8e1d286233e65362c7))
- **cockpit:** Remove AOE_EXPERIMENTAL_COCKPIT env-var gate in [#1098](https://github.com/agent-of-empires/agent-of-empires/pull/1098) by [@njbrake](https://github.com/njbrake) ([`b610a6d`](https://github.com/agent-of-empires/agent-of-empires/commit/b610a6d795f578d58c80411f2aae564a2e586f4d))
- **new-session:** Show path field before title in [#1070](https://github.com/agent-of-empires/agent-of-empires/pull/1070) by [@BTForIT](https://github.com/BTForIT) ([`494a07e`](https://github.com/agent-of-empires/agent-of-empires/commit/494a07e55a88a38eb14f8ad6b2c5babe9c0e6820))
- **profile:** Per-profile host environment variables in [#1117](https://github.com/agent-of-empires/agent-of-empires/pull/1117) by [@BTForIT](https://github.com/BTForIT) ([`7ac3630`](https://github.com/agent-of-empires/agent-of-empires/commit/7ac363097ad5e1a9929c1228c564266644004a5a))
- **tui:** Auto-disable mouse capture under Mosh in [#1116](https://github.com/agent-of-empires/agent-of-empires/pull/1116) by [@BTForIT](https://github.com/BTForIT) ([`7cf0876`](https://github.com/agent-of-empires/agent-of-empires/commit/7cf0876c5e333bcfc41921078ba26dab18fe92a1))
- Observability + logging umbrella (closes #1096) in [#1118](https://github.com/agent-of-empires/agent-of-empires/pull/1118) by [@Seluj78](https://github.com/Seluj78) ([`7461a63`](https://github.com/agent-of-empires/agent-of-empires/commit/7461a63465d56dbcffa0c17848fee25437f33ef0))


### Other

- Cockpit polishing: 9 small fixes across wizard, cockpit, and logs in [#1040](https://github.com/agent-of-empires/agent-of-empires/pull/1040) by [@Seluj78](https://github.com/Seluj78) ([`c505fbc`](https://github.com/agent-of-empires/agent-of-empires/commit/c505fbce143f496ae64b4f6d6bc0eeb7a4a7e1b4))
- Cockpit polishing 2: More cockpit / worktree / sidebar fixes ! in [#1067](https://github.com/agent-of-empires/agent-of-empires/pull/1067) by [@Seluj78](https://github.com/Seluj78) ([`7fdae7b`](https://github.com/agent-of-empires/agent-of-empires/commit/7fdae7b17a6598c12db48d4313e8439b87427941))
- Cockpit polishing 3: memory, diff, subagent, streaming, multi-repo in [#1076](https://github.com/agent-of-empires/agent-of-empires/pull/1076) by [@Seluj78](https://github.com/Seluj78) ([`2044f61`](https://github.com/agent-of-empires/agent-of-empires/commit/2044f61db0d7fb10ce42b9aa2650e1b13d4f240e))
- Two small TUI polish fixes carved from #1022 in [#1077](https://github.com/agent-of-empires/agent-of-empires/pull/1077) by [@njbrake](https://github.com/njbrake) ([`38247ef`](https://github.com/agent-of-empires/agent-of-empires/commit/38247efbb7982a4e0e9a7783fab0f9c8c424af39))
- Cockpit polishing 4: context primer, update banner, base branch picker, sidebar fixes in [#1094](https://github.com/agent-of-empires/agent-of-empires/pull/1094) by [@Seluj78](https://github.com/Seluj78) ([`4a2d872`](https://github.com/agent-of-empires/agent-of-empires/commit/4a2d8726e021707b60b48e51523aa00108c5e29c))



### New Contributors

- [@kimjune01](https://github.com/kimjune01) made their first contribution in [#1042](https://github.com/agent-of-empires/agent-of-empires/pull/1042)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.6.2...v1.7.0
## [1.6.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.6.2) - 2026-05-11



### Bug Fixes

- Webui debug log noise + idempotent session branch deletion in [#992](https://github.com/agent-of-empires/agent-of-empires/pull/992) by [@Seluj78](https://github.com/Seluj78) ([`6516600`](https://github.com/agent-of-empires/agent-of-empires/commit/65166002f06bf4e8803d77ba27f06e3abacb296c))
- **serve:** Web terminal logging + auto-respawn dead pane (#1009) in [#1011](https://github.com/agent-of-empires/agent-of-empires/pull/1011) by [@Seluj78](https://github.com/Seluj78) ([`172fc9a`](https://github.com/agent-of-empires/agent-of-empires/commit/172fc9a33b99eac4183e80f5ca15a1cce922cc85))
- **cli:** Cleaner error when add/init path does not exist in [#987](https://github.com/agent-of-empires/agent-of-empires/pull/987) by [@Seluj78](https://github.com/Seluj78) ([`4ebcf78`](https://github.com/agent-of-empires/agent-of-empires/commit/4ebcf78347b3a6f97271d56fde2f26e158d894e6))


### Features

- Isolate debug-build state from release (#985) in [#995](https://github.com/agent-of-empires/agent-of-empires/pull/995) by [@Seluj78](https://github.com/Seluj78) ([`00fbe3b`](https://github.com/agent-of-empires/agent-of-empires/commit/00fbe3b4508c5d5d457f65e51c6dd7acfdbc7c95))
- **cli:** Add `aoe logs` to view debug/serve logs with a pretty viewer in [#1014](https://github.com/agent-of-empires/agent-of-empires/pull/1014) by [@Seluj78](https://github.com/Seluj78) ([`c3a60ff`](https://github.com/agent-of-empires/agent-of-empires/commit/c3a60fff9d245766f0488da0d8de143dd9fe8e5a))
- **worktree:** Add init_submodules config to skip recursive submodule init in [#1021](https://github.com/agent-of-empires/agent-of-empires/pull/1021) by [@mguthaus](https://github.com/mguthaus) ([`334431b`](https://github.com/agent-of-empires/agent-of-empires/commit/334431b36ba79831a68412d2384362edd23a5ec0))


### Other

- Cockpit polish: SQLite persistence, session/load resume, tool/markdown rendering, offline state in [#1008](https://github.com/agent-of-empires/agent-of-empires/pull/1008) by [@Seluj78](https://github.com/Seluj78) ([`da4df4e`](https://github.com/agent-of-empires/agent-of-empires/commit/da4df4e2678f04eecfd4bdaaefcadbe3f9e20a75))
- Add Qwen Code support and improve container exec test reliability in [#626](https://github.com/agent-of-empires/agent-of-empires/pull/626) by [@ellecer](https://github.com/ellecer) ([`0ab9333`](https://github.com/agent-of-empires/agent-of-empires/commit/0ab93332ff29a33e4bfb55e76d5d34cf5513666c))
- Batch fixes: sidebar sort, browse-dir memory, aoe url, aoe serve --open in [#1012](https://github.com/agent-of-empires/agent-of-empires/pull/1012) by [@Seluj78](https://github.com/Seluj78) ([`efb4106`](https://github.com/agent-of-empires/agent-of-empires/commit/efb4106d0460efc9a9c2fe1df88c6a3d79241ed7))


### Performance

- **worktree:** Parallel workspace creation + tolerate post-checkout hook failures in [#994](https://github.com/agent-of-empires/agent-of-empires/pull/994) by [@Seluj78](https://github.com/Seluj78) ([`9f97d55`](https://github.com/agent-of-empires/agent-of-empires/commit/9f97d5516d5e8edb174aa23a8a5b521628cd7e48))



### New Contributors

- [@ellecer](https://github.com/ellecer) made their first contribution in [#626](https://github.com/agent-of-empires/agent-of-empires/pull/626)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.6.1...v1.6.2
## [1.6.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.6.1) - 2026-05-09



### Bug Fixes

- **docker:** Add unzip to base sandbox image for Kiro CLI installer in [#999](https://github.com/agent-of-empires/agent-of-empires/pull/999) by [@njbrake](https://github.com/njbrake) ([`bf04967`](https://github.com/agent-of-empires/agent-of-empires/commit/bf04967c1609e00c339c0468e2032cf0e2279038))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.6.0...v1.6.1
## [1.6.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.6.0) - 2026-05-09



### Bug Fixes

- **session:** Read Hermes sessions via rusqlite instead of sqlite3 CLI in [#908](https://github.com/agent-of-empires/agent-of-empires/pull/908) by [@jerome-benoit](https://github.com/jerome-benoit) ([`6b45e14`](https://github.com/agent-of-empires/agent-of-empires/commit/6b45e14164abbade10dc94f3a95a10eb1a5cf540))
- **session:** Align opencode DB path resolution with upstream in [#907](https://github.com/agent-of-empires/agent-of-empires/pull/907) by [@jerome-benoit](https://github.com/jerome-benoit) ([`6f121d1`](https://github.com/agent-of-empires/agent-of-empires/commit/6f121d1f27d1b047dabef321003948d4b783a70d))
- **update:** Suppress update prompt while Homebrew formula lags in [#916](https://github.com/agent-of-empires/agent-of-empires/pull/916) by [@njbrake](https://github.com/njbrake) ([`31c4f45`](https://github.com/agent-of-empires/agent-of-empires/commit/31c4f450c5baa3d26a564babfc588d0f87cb8e65))
- Log silently swallowed errors instead of discarding them in [#915](https://github.com/agent-of-empires/agent-of-empires/pull/915) by [@jerome-benoit](https://github.com/jerome-benoit) ([`905b6bf`](https://github.com/agent-of-empires/agent-of-empires/commit/905b6bfdfc1542a98bacc7b7954c9d3dcad529b7))
- **server:** Replace blocking I/O in async functions with tokio equivalents in [#912](https://github.com/agent-of-empires/agent-of-empires/pull/912) by [@jerome-benoit](https://github.com/jerome-benoit) ([`f4a1aa5`](https://github.com/agent-of-empires/agent-of-empires/commit/f4a1aa5f74e5c361e8b8d7e3a99fd86446b8acbe))
- Clarify existing-project session wizard title in [#936](https://github.com/agent-of-empires/agent-of-empires/pull/936) by [@njbrake](https://github.com/njbrake) ([`a18a16e`](https://github.com/agent-of-empires/agent-of-empires/commit/a18a16e4ff3851c56bc2c8dea53606ec3abc8be6))
- Remove topbar settings action in [#937](https://github.com/agent-of-empires/agent-of-empires/pull/937) by [@njbrake](https://github.com/njbrake) ([`61c8d57`](https://github.com/agent-of-empires/agent-of-empires/commit/61c8d572025307c5c1dcf9cd5ae7dc1b67bb2ec8))
- Clarify worktree template setting descriptions in [#938](https://github.com/agent-of-empires/agent-of-empires/pull/938) by [@njbrake](https://github.com/njbrake) ([`2a11732`](https://github.com/agent-of-empires/agent-of-empires/commit/2a11732455bc21e66483e7558fa8807fc35050b1))
- Use links for sidebar session navigation in [#939](https://github.com/agent-of-empires/agent-of-empires/pull/939) by [@njbrake](https://github.com/njbrake) ([`c61ffd6`](https://github.com/agent-of-empires/agent-of-empires/commit/c61ffd67246f1148c27fd8223e3a81422d27b177))
- Respect remote default branch detection in [#940](https://github.com/agent-of-empires/agent-of-empires/pull/940) by [@njbrake](https://github.com/njbrake) ([`b6bbc1d`](https://github.com/agent-of-empires/agent-of-empires/commit/b6bbc1da6099587b0b8e4bbb8f1dce8735bb0718))
- Clarify workflow preset picker in [#941](https://github.com/agent-of-empires/agent-of-empires/pull/941) by [@njbrake](https://github.com/njbrake) ([`dd8ac21`](https://github.com/agent-of-empires/agent-of-empires/commit/dd8ac21c87049a9fd0a1dd9f394864115b14a307))
- Initialize submodules in new worktrees in [#942](https://github.com/agent-of-empires/agent-of-empires/pull/942) by [@njbrake](https://github.com/njbrake) ([`af9b2ea`](https://github.com/agent-of-empires/agent-of-empires/commit/af9b2eaa2c5fda76f49646a3c19f310a71a4e53b))
- **web:** Avoid leaking IME pre-edit keys in [#918](https://github.com/agent-of-empires/agent-of-empires/pull/918) by [@mintisan](https://github.com/mintisan) ([`cd8af79`](https://github.com/agent-of-empires/agent-of-empires/commit/cd8af79bd2aadd0753788a8fa25901061a4b0f34))
- Separate session title from branch in [#943](https://github.com/agent-of-empires/agent-of-empires/pull/943) by [@njbrake](https://github.com/njbrake) ([`96671cc`](https://github.com/agent-of-empires/agent-of-empires/commit/96671cc17bb4697b898647f9c97ad89060b20455))
- Reframe web project flow as session creation in [#944](https://github.com/agent-of-empires/agent-of-empires/pull/944) by [@njbrake](https://github.com/njbrake) ([`c43318f`](https://github.com/agent-of-empires/agent-of-empires/commit/c43318f5ad5e06a406f383314631a9ffbe9b59e3))
- Sync dashboard idle decay from settings in [#947](https://github.com/agent-of-empires/agent-of-empires/pull/947) by [@zerone0x](https://github.com/zerone0x) ([`334dc86`](https://github.com/agent-of-empires/agent-of-empires/commit/334dc8681f4bc2e2d3c0f6683fee09e069463b69))
- **serve:** Raise RLIMIT_NOFILE and clean up tmux child on PTY init failure in [#971](https://github.com/agent-of-empires/agent-of-empires/pull/971) by [@Seluj78](https://github.com/Seluj78) ([`8878473`](https://github.com/agent-of-empires/agent-of-empires/commit/887847384f38790d8fcf85ecd66d5b7517efaa46))
- **serve:** WebSocket heartbeat and idle reaper for terminal connections in [#981](https://github.com/agent-of-empires/agent-of-empires/pull/981) by [@njbrake](https://github.com/njbrake) ([`5e2f6fd`](https://github.com/agent-of-empires/agent-of-empires/commit/5e2f6fdf751647d971a4b7d16e3276a73db2d47c))
- Clean up empty wrapper dirs after worktree removal in [#988](https://github.com/agent-of-empires/agent-of-empires/pull/988) by [@njbrake](https://github.com/njbrake) ([`a7f3cd9`](https://github.com/agent-of-empires/agent-of-empires/commit/a7f3cd94de5b8a897ed90aa760fad86c2c6cff5a))
- **web:** Make sidebar session row a block link so active border and hover fill the row in [#998](https://github.com/agent-of-empires/agent-of-empires/pull/998) by [@Seluj78](https://github.com/Seluj78) ([`8a3879d`](https://github.com/agent-of-empires/agent-of-empires/commit/8a3879d719c1bed30843c04f1065800799a642c4))


### Features

- **cli:** Aoe session restart --all in [#910](https://github.com/agent-of-empires/agent-of-empires/pull/910) by [@BTForIT](https://github.com/BTForIT) ([`edaa1bd`](https://github.com/agent-of-empires/agent-of-empires/commit/edaa1bd28767dbce5fbaefc2a16246baee97087c))
- **sandbox:** Support Podman as a container runtime in [#903](https://github.com/agent-of-empires/agent-of-empires/pull/903) by [@njbrake](https://github.com/njbrake) ([`ff98490`](https://github.com/agent-of-empires/agent-of-empires/commit/ff98490868e44e5835966807ad9a1c0f4edaaefb))
- **container:** Add claude vertex auth forwarding with GCP credential support in [#954](https://github.com/agent-of-empires/agent-of-empires/pull/954) by [@CharlyRipp](https://github.com/CharlyRipp) ([`011001d`](https://github.com/agent-of-empires/agent-of-empires/commit/011001d24f28f80c7ff752826cafb969b1724b67))
- Add Kiro CLI agent support in [#958](https://github.com/agent-of-empires/agent-of-empires/pull/958) by [@nycjay](https://github.com/nycjay) ([`1d8a93c`](https://github.com/agent-of-empires/agent-of-empires/commit/1d8a93c54e6dfdb01775cf19214db41de8a87193))
- **web:** Worktree toggle + cleaner new-session wizard in [#978](https://github.com/agent-of-empires/agent-of-empires/pull/978) by [@X-Skoprio](https://github.com/X-Skoprio) ([`1efbaef`](https://github.com/agent-of-empires/agent-of-empires/commit/1efbaeff8d417fbde70faae3b26514bcd5601c78))
- Multi-repo workspace support (project registry + pickers + dashboard) in [#974](https://github.com/agent-of-empires/agent-of-empires/pull/974) by [@Seluj78](https://github.com/Seluj78) ([`598549e`](https://github.com/agent-of-empires/agent-of-empires/commit/598549e322ffecbf02ccae24ecfc40c4a8e313cc))
- **cockpit:** Native ACP rendering surface (Beta) for all supported agents in [#868](https://github.com/agent-of-empires/agent-of-empires/pull/868) by [@njbrake](https://github.com/njbrake) ([`ffb3794`](https://github.com/agent-of-empires/agent-of-empires/commit/ffb3794ab2e644707755d22806b0da1d78b1de86))


### Other

- Create FUNDING.yml by [@njbrake](https://github.com/njbrake) ([`406417b`](https://github.com/agent-of-empires/agent-of-empires/commit/406417b07f19ef4f8caf9770581d4e9fe0576d26))
- Add Trendshift badge to README by [@njbrake](https://github.com/njbrake) ([`08be017`](https://github.com/agent-of-empires/agent-of-empires/commit/08be0174e7412d625b3aadc290a49cc7d40003bd))
- Compact tool selector with bidirectional cycle navigation in [#977](https://github.com/agent-of-empires/agent-of-empires/pull/977) by [@flowq-C](https://github.com/flowq-C) ([`b83023b`](https://github.com/agent-of-empires/agent-of-empires/commit/b83023b9f12f103e48aed58d69d24d4a0863c1f3))
- Make worktree creation checkbox-driven in the TUI in [#979](https://github.com/agent-of-empires/agent-of-empires/pull/979) by [@dadegallx](https://github.com/dadegallx) ([`0cb9e97`](https://github.com/agent-of-empires/agent-of-empires/commit/0cb9e97853874a37f202dde2849f2bc91576a667))



### New Contributors

- [@Seluj78](https://github.com/Seluj78) made their first contribution in [#998](https://github.com/agent-of-empires/agent-of-empires/pull/998)
- [@X-Skoprio](https://github.com/X-Skoprio) made their first contribution in [#978](https://github.com/agent-of-empires/agent-of-empires/pull/978)
- [@dadegallx](https://github.com/dadegallx) made their first contribution in [#979](https://github.com/agent-of-empires/agent-of-empires/pull/979)
- [@flowq-C](https://github.com/flowq-C) made their first contribution in [#977](https://github.com/agent-of-empires/agent-of-empires/pull/977)
- [@nycjay](https://github.com/nycjay) made their first contribution in [#959](https://github.com/agent-of-empires/agent-of-empires/pull/959)
- [@CharlyRipp](https://github.com/CharlyRipp) made their first contribution in [#954](https://github.com/agent-of-empires/agent-of-empires/pull/954)
- [@mintisan](https://github.com/mintisan) made their first contribution in [#918](https://github.com/agent-of-empires/agent-of-empires/pull/918)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.5.2...v1.6.0
## [1.5.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.5.2) - 2026-05-05



### Bug Fixes

- **hooks:** Detach streamed hooks from controlling TTY (#901) in [#902](https://github.com/agent-of-empires/agent-of-empires/pull/902) by [@njbrake](https://github.com/njbrake) ([`39662df`](https://github.com/agent-of-empires/agent-of-empires/commit/39662df09ce449a55cf1d83c4360b5a938e18cc9))
- **session:** Read opencode session list from SQLite, not subprocess in [#905](https://github.com/agent-of-empires/agent-of-empires/pull/905) by [@njbrake](https://github.com/njbrake) ([`67624b8`](https://github.com/agent-of-empires/agent-of-empires/commit/67624b8275cfd795ba1a5f856d1921c69a5f1599))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.5.1...v1.5.2
## [1.5.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.5.1) - 2026-05-04



### Bug Fixes

- **web:** Cancel momentum decay on exitScrollback in [#858](https://github.com/agent-of-empires/agent-of-empires/pull/858) by [@njbrake](https://github.com/njbrake) ([`39c992b`](https://github.com/agent-of-empires/agent-of-empires/commit/39c992bbde706fa0dd8e1a6e8430c50e65ae1c73))
- **cli:** Use 'aoe' instead of 'agent-of-empires' in CLI hints in [#859](https://github.com/agent-of-empires/agent-of-empires/pull/859) by [@njbrake](https://github.com/njbrake) ([`7158297`](https://github.com/agent-of-empires/agent-of-empires/commit/7158297b7dd29246250d558862ad9728ebea8315))
- Warn on config parse errors instead of silently using defaults in [#867](https://github.com/agent-of-empires/agent-of-empires/pull/867) by [@tun1r](https://github.com/tun1r) ([`8b48e08`](https://github.com/agent-of-empires/agent-of-empires/commit/8b48e087639158bc8e8a6f0f5fe183bf129904ec))
- **tui,web:** Default idle freshness signal to off (opt-in) in [#876](https://github.com/agent-of-empires/agent-of-empires/pull/876) by [@njbrake](https://github.com/njbrake) ([`7f302b2`](https://github.com/agent-of-empires/agent-of-empires/commit/7f302b27bed3a04a12fe2ba77409ce22c9f99798))
- **web:** Sync agent_session_id back to in-memory state after restart in [#877](https://github.com/agent-of-empires/agent-of-empires/pull/877) by [@njbrake](https://github.com/njbrake) ([`e89cd86`](https://github.com/agent-of-empires/agent-of-empires/commit/e89cd865179c83112b2b1601dfac7dc78fd92dc3))
- **web,serve:** Stop login-required token loop, refresh serve.url on rotation in [#878](https://github.com/agent-of-empires/agent-of-empires/pull/878) by [@njbrake](https://github.com/njbrake) ([`dc450f9`](https://github.com/agent-of-empires/agent-of-empires/commit/dc450f9d84683ad1fdedbc423f32c295a59d2172))
- **web:** Stop SIGWINCH on every soft-keyboard cycle on mobile in [#880](https://github.com/agent-of-empires/agent-of-empires/pull/880) by [@njbrake](https://github.com/njbrake) ([`308d12e`](https://github.com/agent-of-empires/agent-of-empires/commit/308d12ed9184c30218f876a6a03b88659a140a4f))
- **tui:** Use actual tmux prefix in welcome dialog and status bar in [#887](https://github.com/agent-of-empires/agent-of-empires/pull/887) by [@redhelix](https://github.com/redhelix) ([`0817195`](https://github.com/agent-of-empires/agent-of-empires/commit/0817195b96b12e22be2c0c6f8374d67f4b5c062e))
- **tui:** Add breathing room between ↵ icon and description in [#895](https://github.com/agent-of-empires/agent-of-empires/pull/895) by [@njbrake](https://github.com/njbrake) ([`bd73cd0`](https://github.com/agent-of-empires/agent-of-empires/commit/bd73cd0e89d015f78c89456999ae66b20e6f859e))
- **tmux:** Pane-based fallback for Claude Code status (#890) in [#893](https://github.com/agent-of-empires/agent-of-empires/pull/893) by [@njbrake](https://github.com/njbrake) ([`0d24b13`](https://github.com/agent-of-empires/agent-of-empires/commit/0d24b13bf20a0f338afc972de642e1eaa8a3809a))
- UTF-8 safe truncate_id in [#896](https://github.com/agent-of-empires/agent-of-empires/pull/896) by [@swamy18](https://github.com/swamy18) ([`3f9617e`](https://github.com/agent-of-empires/agent-of-empires/commit/3f9617e4edf96ef8075defa1ea24952141714bce))


### Features

- **session:** Add Pi session resume in [#852](https://github.com/agent-of-empires/agent-of-empires/pull/852) by [@jerome-benoit](https://github.com/jerome-benoit) ([`942ffb6`](https://github.com/agent-of-empires/agent-of-empires/commit/942ffb66d4128f05fb8030b7725f86876702c5f1))
- **session:** Add Codex session resume in [#853](https://github.com/agent-of-empires/agent-of-empires/pull/853) by [@jerome-benoit](https://github.com/jerome-benoit) ([`db8c9e5`](https://github.com/agent-of-empires/agent-of-empires/commit/db8c9e57e85bc18c1763ec4683168e018f75dac6))
- **session:** Add Gemini CLI session resume in [#854](https://github.com/agent-of-empires/agent-of-empires/pull/854) by [@jerome-benoit](https://github.com/jerome-benoit) ([`ff95113`](https://github.com/agent-of-empires/agent-of-empires/commit/ff95113e7897aa7f33c1fc27c5e45dc2a9b62c61))
- **web:** Toggle terminal focus with Cmd/Ctrl+` in [#857](https://github.com/agent-of-empires/agent-of-empires/pull/857) by [@njbrake](https://github.com/njbrake) ([`80ccff9`](https://github.com/agent-of-empires/agent-of-empires/commit/80ccff9789bfceef6c075eb5c9583576c2592b6e))
- **session:** Adaptive polling with backoff and thread budget in [#860](https://github.com/agent-of-empires/agent-of-empires/pull/860) by [@jerome-benoit](https://github.com/jerome-benoit) ([`ac1bced`](https://github.com/agent-of-empires/agent-of-empires/commit/ac1bced1180cf7d38cba1d24260d058f118ac8af))
- **session:** Add Hermes session resume in [#866](https://github.com/agent-of-empires/agent-of-empires/pull/866) by [@jerome-benoit](https://github.com/jerome-benoit) ([`5daae69`](https://github.com/agent-of-empires/agent-of-empires/commit/5daae698fe536753ecbce7d8cc8e9d6d65755d8b))
- **tui:** Responsive layout for narrow viewports (Mosh/iPhone) in [#865](https://github.com/agent-of-empires/agent-of-empires/pull/865) by [@BTForIT](https://github.com/BTForIT) ([`800e422`](https://github.com/agent-of-empires/agent-of-empires/commit/800e42216bc5e5124680723accb9854962246439))
- **web:** Add merch page and shorten tagline in [#869](https://github.com/agent-of-empires/agent-of-empires/pull/869) by [@njbrake](https://github.com/njbrake) ([`99ca115`](https://github.com/agent-of-empires/agent-of-empires/commit/99ca115c2a79642e78b9dd0a2ba4f64ac78e5181))
- **api:** POST /sessions/{id}/send + GET /sessions/{id}/output in [#861](https://github.com/agent-of-empires/agent-of-empires/pull/861) by [@BTForIT](https://github.com/BTForIT) ([`29ea433`](https://github.com/agent-of-empires/agent-of-empires/commit/29ea433048e816345607331dfa3166e179be7a52))
- **tui:** IPad-friendly ±10 nav (Shift+Up/Down, { / }) + tmux send-keys -- separator in [#862](https://github.com/agent-of-empires/agent-of-empires/pull/862) by [@BTForIT](https://github.com/BTForIT) ([`9185fb0`](https://github.com/agent-of-empires/agent-of-empires/commit/9185fb02fb749ffa4370f940c5596fcc6134e083))
- **tui:** Shorten home title to 'aoe', show full name in help footer in [#871](https://github.com/agent-of-empires/agent-of-empires/pull/871) by [@njbrake](https://github.com/njbrake) ([`2f9b6bf`](https://github.com/agent-of-empires/agent-of-empires/commit/2f9b6bf760f919610232e6860e0f63171bd99cec))
- **tui,web:** Fresh-idle pulse + configurable decay for Stop hook (#863) in [#872](https://github.com/agent-of-empires/agent-of-empires/pull/872) by [@njbrake](https://github.com/njbrake) ([`9c20269`](https://github.com/agent-of-empires/agent-of-empires/commit/9c20269654ae132ecc8df85e2d21c72e3b2db19d))
- **tui:** Add Ctrl+K command palette in [#892](https://github.com/agent-of-empires/agent-of-empires/pull/892) by [@njbrake](https://github.com/njbrake) ([`e169569`](https://github.com/agent-of-empires/agent-of-empires/commit/e1695690693e0901d048f76d18c7c10b4a6dee43))
- **tui:** Tighten status bar footer in [#894](https://github.com/agent-of-empires/agent-of-empires/pull/894) by [@njbrake](https://github.com/njbrake) ([`5290aa6`](https://github.com/agent-of-empires/agent-of-empires/commit/5290aa613b8300153f6d4db4c4468c21330491af))
- **tmux:** Forward OSC 52 clipboard from wrapped agents in [#899](https://github.com/agent-of-empires/agent-of-empires/pull/899) by [@njbrake](https://github.com/njbrake) ([`7ce51b1`](https://github.com/agent-of-empires/agent-of-empires/commit/7ce51b1744a44f4ffea3e20b645e196ff7e99506))



### New Contributors

- [@swamy18](https://github.com/swamy18) made their first contribution in [#896](https://github.com/agent-of-empires/agent-of-empires/pull/896)
- [@redhelix](https://github.com/redhelix) made their first contribution in [#887](https://github.com/agent-of-empires/agent-of-empires/pull/887)
- [@tun1r](https://github.com/tun1r) made their first contribution in [#867](https://github.com/agent-of-empires/agent-of-empires/pull/867)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.5.0...v1.5.1
## [1.5.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.5.0) - 2026-04-29



### Bug Fixes

- **tui:** Show last-activity column at common narrow-pane widths in [#777](https://github.com/agent-of-empires/agent-of-empires/pull/777) by [@BTForIT](https://github.com/BTForIT) ([`bd66795`](https://github.com/agent-of-empires/agent-of-empires/commit/bd66795454009fb0385e29fcc01785ce6a7799bd))
- **tui:** Release mouse capture while the serve URL view is open in [#806](https://github.com/agent-of-empires/agent-of-empires/pull/806) by [@njbrake](https://github.com/njbrake) ([`156d12f`](https://github.com/agent-of-empires/agent-of-empires/commit/156d12fa35c2e3bcfb7e54a141f846a9bc75e4d9))
- **web:** Mobile paste reads URL types and skips iOS keyboard popup in [#809](https://github.com/agent-of-empires/agent-of-empires/pull/809) by [@njbrake](https://github.com/njbrake) ([`c42580c`](https://github.com/agent-of-empires/agent-of-empires/commit/c42580cc0ec43bfeaf2d2056cf4b7feefba79a3a))
- **web:** Pin terminal scroll on wterm scrollTop reset in [#810](https://github.com/agent-of-empires/agent-of-empires/pull/810) by [@njbrake](https://github.com/njbrake) ([`72d0111`](https://github.com/agent-of-empires/agent-of-empires/commit/72d01113e9b2752f84ba8e6d51422643682bf889))
- **web:** Mobile scroll activation + tmux scrollback corruption in [#811](https://github.com/agent-of-empires/agent-of-empires/pull/811) by [@njbrake](https://github.com/njbrake) ([`b961465`](https://github.com/agent-of-empires/agent-of-empires/commit/b961465379afc4f8c2351fd8081bede02f32aaf6))
- **web:** Apply selected profile's overrides when launching sessions in [#812](https://github.com/agent-of-empires/agent-of-empires/pull/812) by [@njbrake](https://github.com/njbrake) ([`a8b2bd4`](https://github.com/agent-of-empires/agent-of-empires/commit/a8b2bd423bba157a02a16347ffdbdaa253098e7f))
- **serve:** Only require cloudflared when tailscale can't carry --remote in [#820](https://github.com/agent-of-empires/agent-of-empires/pull/820) by [@njbrake](https://github.com/njbrake) ([`9bd26bd`](https://github.com/agent-of-empires/agent-of-empires/commit/9bd26bd0dd7612cef97be6d175b058ed7073bd60))
- **tui:** Remove redundant exec to fix sandbox pane death on shells like bash in [#819](https://github.com/agent-of-empires/agent-of-empires/pull/819) by [@blaisepic](https://github.com/blaisepic) ([`e01dd72`](https://github.com/agent-of-empires/agent-of-empires/commit/e01dd7222a98e438aa54624a5120d842fe187dfb))
- **serve:** Stop daemon child from self-detecting via its own PID file in [#821](https://github.com/agent-of-empires/agent-of-empires/pull/821) by [@njbrake](https://github.com/njbrake) ([`7831256`](https://github.com/agent-of-empires/agent-of-empires/commit/78312560cd1bc9cac15684925de9199b8cd8b0a7))
- **agents:** Correct install hints for pi, vibe, droid, and settl in [#823](https://github.com/agent-of-empires/agent-of-empires/pull/823) by [@njbrake](https://github.com/njbrake) ([`0959e21`](https://github.com/agent-of-empires/agent-of-empires/commit/0959e21b4cc777d909fb5bdf5b31e79c0ad3570c))
- **web:** Collapse init-time PTY resize storm causing #807 garbled output in [#822](https://github.com/agent-of-empires/agent-of-empires/pull/822) by [@njbrake](https://github.com/njbrake) ([`843ab99`](https://github.com/agent-of-empires/agent-of-empires/commit/843ab998ccea3b9a8122c6669b30d890a9a714ff))
- **tui:** Show $AOE_INSTANCE_ID in hooks install dialog example in [#824](https://github.com/agent-of-empires/agent-of-empires/pull/824) by [@njbrake](https://github.com/njbrake) ([`e565341`](https://github.com/agent-of-empires/agent-of-empires/commit/e565341a36dc1a4c48b768f12432e6f42fe44bed))
- **serve:** Strip tmux DEC alternate charset to work around wterm#49 in [#837](https://github.com/agent-of-empires/agent-of-empires/pull/837) by [@njbrake](https://github.com/njbrake) ([`c9fd2fe`](https://github.com/agent-of-empires/agent-of-empires/commit/c9fd2fe9b4881756dd64ccd7c22dce7376d8479a))
- **tui:** List dirty files when worktree delete fails (#826) in [#847](https://github.com/agent-of-empires/agent-of-empires/pull/847) by [@njbrake](https://github.com/njbrake) ([`45a6685`](https://github.com/agent-of-empires/agent-of-empires/commit/45a6685d3e8e7112ee3ec2e70d8b5a41c3834711))
- Replace deprecated GenericArray::as_slice with as_ref in [#856](https://github.com/agent-of-empires/agent-of-empires/pull/856) by [@njbrake](https://github.com/njbrake) ([`eab185a`](https://github.com/agent-of-empires/agent-of-empires/commit/eab185af4e1996607ce737716aaf6d0d6d3313ba))


### Features

- **web:** Expose full settings surface in web UI in [#793](https://github.com/agent-of-empires/agent-of-empires/pull/793) by [@njbrake](https://github.com/njbrake) ([`8446b69`](https://github.com/agent-of-empires/agent-of-empires/commit/8446b6910ac147c3689da7f5f7ea7fc53e631bb3))
- **tui:** Mouse scroll and position indicator for preview pane in [#795](https://github.com/agent-of-empires/agent-of-empires/pull/795) by [@hansonkim](https://github.com/hansonkim) ([`f7b3581`](https://github.com/agent-of-empires/agent-of-empires/commit/f7b35810e345d437b3f49cced24dbe537aabff3b))
- **tui:** Add w/W hotkeys to jump to next waiting session in [#796](https://github.com/agent-of-empires/agent-of-empires/pull/796) by [@mguthaus](https://github.com/mguthaus) ([`52746ac`](https://github.com/agent-of-empires/agent-of-empires/commit/52746ac2e3c40113b114fdc5476aec209f26471e))
- **web:** Add URL-based routing for dashboard views in [#808](https://github.com/agent-of-empires/agent-of-empires/pull/808) by [@njbrake](https://github.com/njbrake) ([`68a24a3`](https://github.com/agent-of-empires/agent-of-empires/commit/68a24a3ce737b03b5071e1925d211909867538d0))
- Detect Claude fullscreen renderer to simplify mobile path in [#829](https://github.com/agent-of-empires/agent-of-empires/pull/829) by [@njbrake](https://github.com/njbrake) ([`150d331`](https://github.com/agent-of-empires/agent-of-empires/commit/150d33133b0bdcbdebab8b617edffde2fee2ccf3))
- **session:** Claude session resume MVP in [#838](https://github.com/agent-of-empires/agent-of-empires/pull/838) by [@njbrake](https://github.com/njbrake) ([`3013a83`](https://github.com/agent-of-empires/agent-of-empires/commit/3013a83c8fc0639f62adfa1ef4a82998c92fc5c2))
- Add Hermes agent support in [#846](https://github.com/agent-of-empires/agent-of-empires/pull/846) by [@huilang021x](https://github.com/huilang021x) ([`91df915`](https://github.com/agent-of-empires/agent-of-empires/commit/91df9156c1aeb5f71acd7a74457e615c6aafd884))
- **session:** Add OpenCode session resume in [#850](https://github.com/agent-of-empires/agent-of-empires/pull/850) by [@jerome-benoit](https://github.com/jerome-benoit) ([`0f2e191`](https://github.com/agent-of-empires/agent-of-empires/commit/0f2e1910b535d2569ebbca8fb2c36818424096f3))
- **session:** Add Mistral Vibe session resume in [#851](https://github.com/agent-of-empires/agent-of-empires/pull/851) by [@jerome-benoit](https://github.com/jerome-benoit) ([`6a962ae`](https://github.com/agent-of-empires/agent-of-empires/commit/6a962ae709676e6b6e528c603ea099cb0e03b585))
- In-app self-update with aoe update and a TUI hotkey in [#835](https://github.com/agent-of-empires/agent-of-empires/pull/835) by [@weedgrease](https://github.com/weedgrease) ([`f3d6d88`](https://github.com/agent-of-empires/agent-of-empires/commit/f3d6d88ca4dbacc54c10be1a582c7d7dc9b94378))


### Other

- Update README.md by [@njbrake](https://github.com/njbrake) ([`0858a32`](https://github.com/agent-of-empires/agent-of-empires/commit/0858a3216b1fa6cdf52c578ccdb8f9e533a41863))



### New Contributors

- [@weedgrease](https://github.com/weedgrease) made their first contribution in [#835](https://github.com/agent-of-empires/agent-of-empires/pull/835)
- [@huilang021x](https://github.com/huilang021x) made their first contribution in [#846](https://github.com/agent-of-empires/agent-of-empires/pull/846)
- [@mguthaus](https://github.com/mguthaus) made their first contribution in [#796](https://github.com/agent-of-empires/agent-of-empires/pull/796)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.4.6...v1.5.0
## [1.4.6](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.4.6) - 2026-04-24



### Bug Fixes

- **server:** Prevent daemon orphaning on failed re-spawn in [#742](https://github.com/agent-of-empires/agent-of-empires/pull/742) by [@njbrake](https://github.com/njbrake) ([`ddb05bc`](https://github.com/agent-of-empires/agent-of-empires/commit/ddb05bc8fe08002ea72458988ad59485b2231df2))
- **ci:** Apply cargo fmt to serve.rs in [#745](https://github.com/agent-of-empires/agent-of-empires/pull/745) by [@njbrake](https://github.com/njbrake) ([`2b86fb7`](https://github.com/agent-of-empires/agent-of-empires/commit/2b86fb703e7f5d40003901cc7ed3a7bfa43295a9))
- **web:** Fix mobile keyboard hiding terminal content and FAB state in [#746](https://github.com/agent-of-empires/agent-of-empires/pull/746) by [@njbrake](https://github.com/njbrake) ([`ba98279`](https://github.com/agent-of-empires/agent-of-empires/commit/ba9827944da144f50979b62de41562206eb9fa0f))
- Delay Enter after send-keys for Codex paste-burst suppression in [#749](https://github.com/agent-of-empires/agent-of-empires/pull/749) by [@njbrake](https://github.com/njbrake) ([`db01533`](https://github.com/agent-of-empires/agent-of-empires/commit/db01533c79511d8e0e4d040777675e8e3706800c))
- **web:** Wrap localStorage.setItem in try/catch in useWebSettings update() in [#751](https://github.com/agent-of-empires/agent-of-empires/pull/751) by [@njbrake](https://github.com/njbrake) ([`c028546`](https://github.com/agent-of-empires/agent-of-empires/commit/c028546be24016b98ccd7ff2f436fb3f8c784c92))
- Update rand 0.10.0 → 0.10.1 to resolve RUSTSEC-2026-0097 in [#750](https://github.com/agent-of-empires/agent-of-empires/pull/750) by [@njbrake](https://github.com/njbrake) ([`477f6f3`](https://github.com/agent-of-empires/agent-of-empires/commit/477f6f33a1afb621fa583c93887270d3ff2a8d53))
- **docs:** Resolve asset paths for guides in subdirectories in [#752](https://github.com/agent-of-empires/agent-of-empires/pull/752) by [@njbrake](https://github.com/njbrake) ([`726078f`](https://github.com/agent-of-empires/agent-of-empires/commit/726078f616cd11982274eef08a34fffffa045709))
- **web:** Prevent mobile context menu from closing on finger lift in [#753](https://github.com/agent-of-empires/agent-of-empires/pull/753) by [@njbrake](https://github.com/njbrake) ([`12b4f13`](https://github.com/agent-of-empires/agent-of-empires/commit/12b4f139c18e90fbae83fed3e987b29caa3b0ace))
- **web:** Keep terminal cursor visible when mobile keyboard opens in [#759](https://github.com/agent-of-empires/agent-of-empires/pull/759) by [@njbrake](https://github.com/njbrake) ([`e7c0baa`](https://github.com/agent-of-empires/agent-of-empires/commit/e7c0baa041386a2735ebee384794057a4c76d65e))
- Stop session restart loop for fish/nu/pwsh shell users in [#758](https://github.com/agent-of-empires/agent-of-empires/pull/758) by [@njbrake](https://github.com/njbrake) ([`d08de28`](https://github.com/agent-of-empires/agent-of-empires/commit/d08de282df60b8d23dd74c0590022a0c2e525d62))
- Exec tmux default shell to prevent fish reattach restart loop (#757) in [#760](https://github.com/agent-of-empires/agent-of-empires/pull/760) by [@njbrake](https://github.com/njbrake) ([`0be8d78`](https://github.com/agent-of-empires/agent-of-empires/commit/0be8d78a04393691644f5083cd608a6833d344b1))
- Cleanup unused fields, sort refactor, and small fixes from #762 review in [#766](https://github.com/agent-of-empires/agent-of-empires/pull/766) by [@njbrake](https://github.com/njbrake) ([`19ad0d0`](https://github.com/agent-of-empires/agent-of-empires/commit/19ad0d0bb85872cc38b20b624e1bc3ccb895b05f))
- Rustfmt violation and rustls-webpki security advisory (RUSTSEC-2026-0104) in [#774](https://github.com/agent-of-empires/agent-of-empires/pull/774) by [@njbrake](https://github.com/njbrake) ([`22d5fe9`](https://github.com/agent-of-empires/agent-of-empires/commit/22d5fe931fc90aef9373243b09cae6c2c0f1951c))
- **tests:** Use ControlOrMeta+k for cross-platform Playwright compat in [#769](https://github.com/agent-of-empires/agent-of-empires/pull/769) by [@gdw2vs](https://github.com/gdw2vs) ([`d03b4e8`](https://github.com/agent-of-empires/agent-of-empires/commit/d03b4e844f08e14497f55f54587a0f24a87f1d96))
- **web:** Enable mouse wheel scrolling in desktop terminal pane in [#779](https://github.com/agent-of-empires/agent-of-empires/pull/779) by [@njbrake](https://github.com/njbrake) ([`75a72c9`](https://github.com/agent-of-empires/agent-of-empires/commit/75a72c9d00200b09a38eaea8a39affdde42c6fd7))
- **web:** Pause claude while user reads scrollback on mobile & desktop in [#781](https://github.com/agent-of-empires/agent-of-empires/pull/781) by [@njbrake](https://github.com/njbrake) ([`5408973`](https://github.com/agent-of-empires/agent-of-empires/commit/540897378745ae023ff2a901b1820bf0072ef49e))
- **diff:** Scroll branch select dialog when branches overflow in [#780](https://github.com/agent-of-empires/agent-of-empires/pull/780) by [@hansonkim](https://github.com/hansonkim) ([`88ad06f`](https://github.com/agent-of-empires/agent-of-empires/commit/88ad06f85236049718b2ad4c522463283c5f4f9b))
- **web:** Dismiss settings overlay when selecting a session in [#783](https://github.com/agent-of-empires/agent-of-empires/pull/783) by [@njbrake](https://github.com/njbrake) ([`9a95b09`](https://github.com/agent-of-empires/agent-of-empires/commit/9a95b09be45c839613a09ba7c66d3dd6a3e89e2e))
- **web:** Focus agent terminal instead of shell on new session in [#784](https://github.com/agent-of-empires/agent-of-empires/pull/784) by [@njbrake](https://github.com/njbrake) ([`f8793d9`](https://github.com/agent-of-empires/agent-of-empires/commit/f8793d9fc10ae69171e0e6f49c4b77c9c155360b))
- **web:** Remove "Repeat last session" sidebar button in [#785](https://github.com/agent-of-empires/agent-of-empires/pull/785) by [@njbrake](https://github.com/njbrake) ([`add1816`](https://github.com/agent-of-empires/agent-of-empires/commit/add1816307f124eb0d2f010bf73434944d780f04))
- **web:** Remove diff file count badge from top bar in [#786](https://github.com/agent-of-empires/agent-of-empires/pull/786) by [@njbrake](https://github.com/njbrake) ([`bb9778b`](https://github.com/agent-of-empires/agent-of-empires/commit/bb9778b7296400cb26270f20117924a6d12142f8))
- **tui:** Keep TUI responsive during worktree creation in [#790](https://github.com/agent-of-empires/agent-of-empires/pull/790) by [@njbrake](https://github.com/njbrake) ([`558db86`](https://github.com/agent-of-empires/agent-of-empires/commit/558db86d86c9adc28752e523c13386b6a924d3a6))


### Features

- Web Push notifications for the dashboard in [#741](https://github.com/agent-of-empires/agent-of-empires/pull/741) by [@njbrake](https://github.com/njbrake) ([`5a8320e`](https://github.com/agent-of-empires/agent-of-empires/commit/5a8320e5d2468ff10190d88807b15d5cd520e784))
- Prefer Tailscale Funnel over Cloudflare quick tunnel for stable PWA-installable HTTPS in [#744](https://github.com/agent-of-empires/agent-of-empires/pull/744) by [@njbrake](https://github.com/njbrake) ([`7e21f0b`](https://github.com/agent-of-empires/agent-of-empires/commit/7e21f0b46ef4367796136c29e95905bd1798f58a))
- **diff:** Add merge conflict support to diff view in [#747](https://github.com/agent-of-empires/agent-of-empires/pull/747) by [@blaisepic](https://github.com/blaisepic) ([`d2faa0a`](https://github.com/agent-of-empires/agent-of-empires/commit/d2faa0a9065892937081adc839ac437f1c8df176))
- **tui:** Opt-in palette color_mode for 256-color terminals in [#756](https://github.com/agent-of-empires/agent-of-empires/pull/756) by [@BTForIT](https://github.com/BTForIT) ([`360600f`](https://github.com/agent-of-empires/agent-of-empires/commit/360600f2e9d5374915e510e65fed973eabc4433d))
- **tui:** Opt-in strict_hotkeys mode — require Shift/Ctrl for destructive actions in [#755](https://github.com/agent-of-empires/agent-of-empires/pull/755) by [@BTForIT](https://github.com/BTForIT) ([`2809052`](https://github.com/agent-of-empires/agent-of-empires/commit/2809052c3b417cb1dc1dd6157f70f49463383177))
- **web:** Primary-client model for multi-device terminal resize in [#761](https://github.com/agent-of-empires/agent-of-empires/pull/761) by [@njbrake](https://github.com/njbrake) ([`86882ef`](https://github.com/agent-of-empires/agent-of-empires/commit/86882efe3da53974bcfc6b3b49e2d25a7db82f49))
- **git:** Fetch remote before creating worktrees in [#763](https://github.com/agent-of-empires/agent-of-empires/pull/763) by [@njbrake](https://github.com/njbrake) ([`9e1896d`](https://github.com/agent-of-empires/agent-of-empires/commit/9e1896d228d15af93fbe0e0609fcd096a44c1d88))
- **tui:** Last-activity column + LastActivity sort in [#762](https://github.com/agent-of-empires/agent-of-empires/pull/762) by [@BTForIT](https://github.com/BTForIT) ([`16bdfad`](https://github.com/agent-of-empires/agent-of-empires/commit/16bdfad3a83247dd8f01eb2b2239df17b7f08bf1))
- **ci:** Add Playwright tests to GitHub Actions (#764) in [#767](https://github.com/agent-of-empires/agent-of-empires/pull/767) by [@njbrake](https://github.com/njbrake) ([`52f39f4`](https://github.com/agent-of-empires/agent-of-empires/commit/52f39f48384d5378e78472cdb12225bc8fb9e38a))
- Persist serve passphrase and open session on notification tap in [#770](https://github.com/agent-of-empires/agent-of-empires/pull/770) by [@njbrake](https://github.com/njbrake) ([`ed44287`](https://github.com/agent-of-empires/agent-of-empires/commit/ed44287e0339ee112805298b1d42d8fcf903c907))
- **push:** Suppress notifications when user is actively using aoe in [#773](https://github.com/agent-of-empires/agent-of-empires/pull/773) by [@njbrake](https://github.com/njbrake) ([`930121c`](https://github.com/agent-of-empires/agent-of-empires/commit/930121c1f78b45a97cd19af51ca0b2fa388b9e3c))
- **serve:** Persistent passphrase, full-page view, edit/restart controls in [#775](https://github.com/agent-of-empires/agent-of-empires/pull/775) by [@njbrake](https://github.com/njbrake) ([`ca813d3`](https://github.com/agent-of-empires/agent-of-empires/commit/ca813d342077c9507f3b8e6fc99e7de3a69e7ee7))
- **web:** Syntax highlighting in the diff viewer in [#776](https://github.com/agent-of-empires/agent-of-empires/pull/776) by [@njbrake](https://github.com/njbrake) ([`710d263`](https://github.com/agent-of-empires/agent-of-empires/commit/710d26330156ee42603f83d55a9e6c53df9ebf4e))
- **web:** Keyboard FAB and touch drag handle for paired terminal in [#782](https://github.com/agent-of-empires/agent-of-empires/pull/782) by [@njbrake](https://github.com/njbrake) ([`84e4008`](https://github.com/agent-of-empires/agent-of-empires/commit/84e4008257dd28e73ad492c97658d1f1fa21e054))
- **web:** Focus ring and embedded styling for terminal panels in [#787](https://github.com/agent-of-empires/agent-of-empires/pull/787) by [@njbrake](https://github.com/njbrake) ([`3428053`](https://github.com/agent-of-empires/agent-of-empires/commit/34280532105892e201919d0262d951a16ee3904c))
- Onboarding experience when no AI agents are installed in [#788](https://github.com/agent-of-empires/agent-of-empires/pull/788) by [@njbrake](https://github.com/njbrake) ([`2e89e37`](https://github.com/agent-of-empires/agent-of-empires/commit/2e89e379c6561a4178a5b7f3c9d87fb925f8e96d))
- **web:** File tree in diff viewer with per-file status in [#791](https://github.com/agent-of-empires/agent-of-empires/pull/791) by [@njbrake](https://github.com/njbrake) ([`d5127bf`](https://github.com/agent-of-empires/agent-of-empires/commit/d5127bfe126eb66be1f0758bf3fa73d555170457))
- **web:** Token entry page for re-authentication after token rotation in [#792](https://github.com/agent-of-empires/agent-of-empires/pull/792) by [@njbrake](https://github.com/njbrake) ([`3fa56e9`](https://github.com/agent-of-empires/agent-of-empires/commit/3fa56e98be559d64fa8d322c51f23df0eb670552))


### Other

- Dashboard hardening: WS backoff, CSP, cleanup-cache struct in [#739](https://github.com/agent-of-empires/agent-of-empires/pull/739) by [@njbrake](https://github.com/njbrake) ([`5c3db0d`](https://github.com/agent-of-empires/agent-of-empires/commit/5c3db0d2f70fa640665850d1929dfafbab29f4b7))



### New Contributors

- [@BTForIT](https://github.com/BTForIT) made their first contribution in [#762](https://github.com/agent-of-empires/agent-of-empires/pull/762)
- [@blaisepic](https://github.com/blaisepic) made their first contribution in [#747](https://github.com/agent-of-empires/agent-of-empires/pull/747)
- [@codey-byrne](https://github.com/codey-byrne) made their first contribution in [#743](https://github.com/agent-of-empires/agent-of-empires/pull/743)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.4.5...v1.4.6
## [1.4.5](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.4.5) - 2026-04-18



### Bug Fixes

- **ci:** Skip nix npm hash commit when hash is unchanged in [#702](https://github.com/agent-of-empires/agent-of-empires/pull/702) by [@njbrake](https://github.com/njbrake) ([`980b5a9`](https://github.com/agent-of-empires/agent-of-empires/commit/980b5a9663e0eb2e0d31d871b87d57602331c36a))
- **tui:** Restore inline container/host indicator in terminal session list in [#708](https://github.com/agent-of-empires/agent-of-empires/pull/708) by [@njbrake](https://github.com/njbrake) ([`bbebd00`](https://github.com/agent-of-empires/agent-of-empires/commit/bbebd00a74692e31e4c5a3ab6de1a34630317042))
- **web:** Replace disconnect toast spam with persistent banner in [#711](https://github.com/agent-of-empires/agent-of-empires/pull/711) by [@njbrake](https://github.com/njbrake) ([`3e87c01`](https://github.com/agent-of-empires/agent-of-empires/commit/3e87c0106f526845c3f13d4a596ce7850b39dfd4))
- **ci:** Chain cachix build after npm hash update to prevent race in [#712](https://github.com/agent-of-empires/agent-of-empires/pull/712) by [@njbrake](https://github.com/njbrake) ([`7337550`](https://github.com/agent-of-empires/agent-of-empires/commit/7337550f5107295a7d9ac1f4397d47d6cb6dd649))
- **web:** Persist TUI serve port so dashboard URL stays stable in [#713](https://github.com/agent-of-empires/agent-of-empires/pull/713) by [@njbrake](https://github.com/njbrake) ([`aa2d9fb`](https://github.com/agent-of-empires/agent-of-empires/commit/aa2d9fb8910430e9034e7c271ca74988064fb964))
- **nix:** Restore resolved URLs in package-lock.json in [#714](https://github.com/agent-of-empires/agent-of-empires/pull/714) by [@njbrake](https://github.com/njbrake) ([`01926b8`](https://github.com/agent-of-empires/agent-of-empires/commit/01926b8f1b54741d9a047c571bdc65c30618b7f6))
- **web:** Increase EMPIRES title glow visibility on desktop in [#720](https://github.com/agent-of-empires/agent-of-empires/pull/720) by [@njbrake](https://github.com/njbrake) ([`8caeb21`](https://github.com/agent-of-empires/agent-of-empires/commit/8caeb21a44db4d44963f79965aa9925a7a2e337b))
- **server:** Prevent daemon from dying on SIGHUP/SIGTERM in [#727](https://github.com/agent-of-empires/agent-of-empires/pull/727) by [@njbrake](https://github.com/njbrake) ([`5494e8b`](https://github.com/agent-of-empires/agent-of-empires/commit/5494e8b8b06618f742de4edda29b391df2a63fe7))
- **web:** Prevent mobile sidebar from overlapping header in [#725](https://github.com/agent-of-empires/agent-of-empires/pull/725) by [@njbrake](https://github.com/njbrake) ([`95213be`](https://github.com/agent-of-empires/agent-of-empires/commit/95213bef763822f572506afa7b23e52385f9493b))
- **web:** Mobile UX improvements: sidebar keyboard dismiss, auto-navigate, iOS FAB fix in [#726](https://github.com/agent-of-empires/agent-of-empires/pull/726) by [@njbrake](https://github.com/njbrake) ([`cd0c2c4`](https://github.com/agent-of-empires/agent-of-empires/commit/cd0c2c4f4c36e5f8caa5cfd4c430c4299c4297be))
- **server:** Drop useless .into() flagged by clippy::useless_conversion in [#738](https://github.com/agent-of-empires/agent-of-empires/pull/738) by [@njbrake](https://github.com/njbrake) ([`ea39a4b`](https://github.com/agent-of-empires/agent-of-empires/commit/ea39a4b5b3f43a34f7f6975b07df1d53cac75678))


### Features

- **web:** Mobile-first project creation, profile selection, and settings in [#701](https://github.com/agent-of-empires/agent-of-empires/pull/701) by [@njbrake](https://github.com/njbrake) ([`cb63d06`](https://github.com/agent-of-empires/agent-of-empires/commit/cb63d06bd6bca427536e6500efbeda61ccdec6c3))
- Add aoe-with-web Nix package target with embedded web UI in [#700](https://github.com/agent-of-empires/agent-of-empires/pull/700) by [@gdw2vs](https://github.com/gdw2vs) ([`f22b2ab`](https://github.com/agent-of-empires/agent-of-empires/commit/f22b2abbe3685ee258dc030963c425c63b8795a3))
- **web:** Replace xterm.js with wterm in [#705](https://github.com/agent-of-empires/agent-of-empires/pull/705) by [@njbrake](https://github.com/njbrake) ([`8fd0d7b`](https://github.com/agent-of-empires/agent-of-empires/commit/8fd0d7b68145949529151a763d3a1351ac3fbeb8))
- **web:** Optimistic session creation, sidebar shortcuts, Mac-only Cmd+K in [#709](https://github.com/agent-of-empires/agent-of-empires/pull/709) by [@njbrake](https://github.com/njbrake) ([`d9a63c8`](https://github.com/agent-of-empires/agent-of-empires/commit/d9a63c830a87b1f026dcfc072c324276be09495f))
- **web:** Add per-project "new session" button to dashboard cards in [#710](https://github.com/agent-of-empires/agent-of-empires/pull/710) by [@njbrake](https://github.com/njbrake) ([`7099281`](https://github.com/agent-of-empires/agent-of-empires/commit/70992816ff933d5cda9bd1bc75c716288b502ab2))
- **web:** Ability to delete sessions in [#707](https://github.com/agent-of-empires/agent-of-empires/pull/707) by [@njbrake](https://github.com/njbrake) ([`558bbdc`](https://github.com/agent-of-empires/agent-of-empires/commit/558bbdc589fcd2bc9f6776c2b660fddcebf35311))
- **web:** Show repo owner avatar next to project name in [#716](https://github.com/agent-of-empires/agent-of-empires/pull/716) by [@njbrake](https://github.com/njbrake) ([`aedf6fe`](https://github.com/agent-of-empires/agent-of-empires/commit/aedf6fe4d8b71720b5b4d0ebfc482dd4e2da6cc6))
- **web:** Clone from URL, centered wizard, launch shortcut in [#717](https://github.com/agent-of-empires/agent-of-empires/pull/717) by [@njbrake](https://github.com/njbrake) ([`04cd699`](https://github.com/agent-of-empires/agent-of-empires/commit/04cd6998f5485ab0bdbdabf0adb121c69def412d))
- **web:** Better home screen with branded launch pad in [#719](https://github.com/agent-of-empires/agent-of-empires/pull/719) by [@njbrake](https://github.com/njbrake) ([`566539f`](https://github.com/agent-of-empires/agent-of-empires/commit/566539f4d50304b57d1b1abf7dfc0f685bc434e9))
- **web:** Add right-edge swipe to open diff/shell panel on mobile in [#723](https://github.com/agent-of-empires/agent-of-empires/pull/723) by [@njbrake](https://github.com/njbrake) ([`248f4fa`](https://github.com/agent-of-empires/agent-of-empires/commit/248f4fae82b53a56d92f6e982ccc2aaff7903249))
- **web:** Add virtual keyboard bar to right panel terminal on mobile in [#724](https://github.com/agent-of-empires/agent-of-empires/pull/724) by [@njbrake](https://github.com/njbrake) ([`9650560`](https://github.com/agent-of-empires/agent-of-empires/commit/9650560101690c8a8268839f4841443535b6d83c))
- **web:** IOS mobile terminal improvements (scroll, paste, keyboard, backspace) in [#728](https://github.com/agent-of-empires/agent-of-empires/pull/728) by [@njbrake](https://github.com/njbrake) ([`8a10e5e`](https://github.com/agent-of-empires/agent-of-empires/commit/8a10e5e826943c9f9dd570f73d93a65550473573))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.4.3...v1.4.5
## [1.4.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.4.3) - 2026-04-16



### Bug Fixes

- **web:** Make auth survive iOS PWA home-screen launches in [#694](https://github.com/agent-of-empires/agent-of-empires/pull/694) by [@njbrake](https://github.com/njbrake) ([`ae0b0d6`](https://github.com/agent-of-empires/agent-of-empires/commit/ae0b0d6bc13930e87f48b740f452034de54ff44a))
- **web:** Fix iOS mobile keyboard detection, layout, and key handling in [#696](https://github.com/agent-of-empires/agent-of-empires/pull/696) by [@njbrake](https://github.com/njbrake) ([`12cce28`](https://github.com/agent-of-empires/agent-of-empires/commit/12cce28176a7d1610b67e9c5ced09400a8777d94))
- **tui:** Cursor follows selected session after deletion in [#699](https://github.com/agent-of-empires/agent-of-empires/pull/699) by [@njbrake](https://github.com/njbrake) ([`aec70bb`](https://github.com/agent-of-empires/agent-of-empires/commit/aec70bbc73ccf1aa045d007a372a77c44a886383))


### Features

- **web:** Mobile sidebar swipe + long-press rename in [#695](https://github.com/agent-of-empires/agent-of-empires/pull/695) by [@njbrake](https://github.com/njbrake) ([`d840fad`](https://github.com/agent-of-empires/agent-of-empires/commit/d840fadbff14f9c9c23ae35fc51e785144d303d4))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.4.2...v1.4.3
## [1.4.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.4.2) - 2026-04-15



### Bug Fixes

- **web:** Restart dead agent sessions on attach in [#690](https://github.com/agent-of-empires/agent-of-empires/pull/690) by [@njbrake](https://github.com/njbrake) ([`2b696ac`](https://github.com/agent-of-empires/agent-of-empires/commit/2b696ac23e8f0b1b164fceda6a78da72b08d9a52))


### Features

- **web:** Pinch-to-zoom for terminal font size in [#691](https://github.com/agent-of-empires/agent-of-empires/pull/691) by [@njbrake](https://github.com/njbrake) ([`f9d12dc`](https://github.com/agent-of-empires/agent-of-empires/commit/f9d12dcb9f084280b1e08d99ff73317884b77e1c))
- **tui:** Serve dialog picks local network or Cloudflare tunnel in [#692](https://github.com/agent-of-empires/agent-of-empires/pull/692) by [@njbrake](https://github.com/njbrake) ([`0e91d68`](https://github.com/agent-of-empires/agent-of-empires/commit/0e91d683db2783b1fc4b246b322e403b4eae4b0c))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.4.1...v1.4.2
## [1.4.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.4.1) - 2026-04-15



### Features

- **web:** Working mobile terminal scroll via PTY wheel events in [#688](https://github.com/agent-of-empires/agent-of-empires/pull/688) by [@njbrake](https://github.com/njbrake) ([`2be4b25`](https://github.com/agent-of-empires/agent-of-empires/commit/2be4b2583cb15d67fa41608a1aecdf27ce96ab41))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.4.0...v1.4.1
## [1.4.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.4.0) - 2026-04-15



### Bug Fixes

- **build:** Reinstall web deps when package.json/package-lock.json is newer in [#685](https://github.com/agent-of-empires/agent-of-empires/pull/685) by [@njbrake](https://github.com/njbrake) ([`dc69d61`](https://github.com/agent-of-empires/agent-of-empires/commit/dc69d61451487cac198f3cf4a7e431c744560941))
- Remove stale version field from OpenClaw SKILL.md frontmatter in [#686](https://github.com/agent-of-empires/agent-of-empires/pull/686) by [@njbrake](https://github.com/njbrake) ([`ec22063`](https://github.com/agent-of-empires/agent-of-empires/commit/ec2206315fa02db146cccc5a7154e907a6f9ca2d))
- **tui:** Redisplay passphrase when reopening Remote Access dialog in [#687](https://github.com/agent-of-empires/agent-of-empires/pull/687) by [@njbrake](https://github.com/njbrake) ([`ae74a6a`](https://github.com/agent-of-empires/agent-of-empires/commit/ae74a6a511a79ed359d0d4c7301e53420a6ed0ad))


### Features

- **tui:** Press R for remote access over Cloudflare Tunnel in [#683](https://github.com/agent-of-empires/agent-of-empires/pull/683) by [@njbrake](https://github.com/njbrake) ([`eb0f658`](https://github.com/agent-of-empires/agent-of-empires/commit/eb0f658bd2ca3dd80a00fc7e518b6e9bc9e6ebcc))
- SFX Volume Setting  in [#681](https://github.com/agent-of-empires/agent-of-empires/pull/681) by [@metal-gabe](https://github.com/metal-gabe) ([`751ef74`](https://github.com/agent-of-empires/agent-of-empires/commit/751ef746d9dac7cc31f09760ac917bb074a56f71))
- **web:** DX polish — error context, version, security settings, toasts in [#684](https://github.com/agent-of-empires/agent-of-empires/pull/684) by [@njbrake](https://github.com/njbrake) ([`b2e523f`](https://github.com/agent-of-empires/agent-of-empires/commit/b2e523f28e12d585d868c45540cd31d6301c8fd7))


### Other

- Command palette and top app bar (#655) in [#682](https://github.com/agent-of-empires/agent-of-empires/pull/682) by [@njbrake](https://github.com/njbrake) ([`e5e23f7`](https://github.com/agent-of-empires/agent-of-empires/commit/e5e23f76a3d465dad743eae76138051da020f93f))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.3.0...v1.4.0
## [1.3.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.3.0) - 2026-04-14



### Bug Fixes

- **server:** Serve embedded static files from SPA fallback in [#646](https://github.com/agent-of-empires/agent-of-empires/pull/646) by [@njbrake](https://github.com/njbrake) ([`7e6e992`](https://github.com/agent-of-empires/agent-of-empires/commit/7e6e992966f9dd8ae76f906661806e370d1bd87c))
- Prevent env var secret leakage in docker exec argv in [#647](https://github.com/agent-of-empires/agent-of-empires/pull/647) by [@njbrake](https://github.com/njbrake) ([`6acad72`](https://github.com/agent-of-empires/agent-of-empires/commit/6acad725c7b30678a4cf4f1a8858f9018790226e))
- **sandbox:** Seed GH_TOKEN credential helper in .sandbox-gitconfig in [#653](https://github.com/agent-of-empires/agent-of-empires/pull/653) by [@njbrake](https://github.com/njbrake) ([`2196796`](https://github.com/agent-of-empires/agent-of-empires/commit/21967967e022c18578e976f3b107fbfd27412252))


### Features

- **web:** Add passphrase login as second-factor auth for web dashboard in [#641](https://github.com/agent-of-empires/agent-of-empires/pull/641) by [@njbrake](https://github.com/njbrake) ([`f219d9f`](https://github.com/agent-of-empires/agent-of-empires/commit/f219d9ff0d8ae024e5fa3385963a3660c26c6c86))
- **web:** Mobile terminal UX with virtual key toolbar and touch scroll in [#644](https://github.com/agent-of-empires/agent-of-empires/pull/644) by [@njbrake](https://github.com/njbrake) ([`8df87ff`](https://github.com/agent-of-empires/agent-of-empires/commit/8df87ff3667a0e256290d9943683513b06cfb965))
- **tui:** Allow hooks to run in background with session list spinner in [#639](https://github.com/agent-of-empires/agent-of-empires/pull/639) by [@njbrake](https://github.com/njbrake) ([`6a8447b`](https://github.com/agent-of-empires/agent-of-empires/commit/6a8447b7061def6bbbd1d879a294db182709f2d9))
- **tui:** Smarter session display and group-by-project mode in [#649](https://github.com/agent-of-empires/agent-of-empires/pull/649) by [@njbrake](https://github.com/njbrake) ([`99b0f5a`](https://github.com/agent-of-empires/agent-of-empires/commit/99b0f5a28f680d68fd935b0884f08078daa50110))
- **web:** Per-file diff viewer, resizable splits, dashboard redesign in [#652](https://github.com/agent-of-empires/agent-of-empires/pull/652) by [@njbrake](https://github.com/njbrake) ([`d3cfc19`](https://github.com/agent-of-empires/agent-of-empires/commit/d3cfc191610d6b294474ecaf91ac12c2a5531238))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.2.0...v1.3.0
## [1.2.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.2.0) - 2026-04-13



### Bug Fixes

- Replace invalid .npmrc `before=7d` with `min-release-age=7` in [#589](https://github.com/agent-of-empires/agent-of-empires/pull/589) by [@njbrake](https://github.com/njbrake) ([`1bf2505`](https://github.com/agent-of-empires/agent-of-empires/commit/1bf2505235c20c4ad1ba6ca174627bb5e2dd7696))
- Restore dev-release Cargo profile for faster local builds in [#592](https://github.com/agent-of-empires/agent-of-empires/pull/592) by [@njbrake](https://github.com/njbrake) ([`282edf9`](https://github.com/agent-of-empires/agent-of-empires/commit/282edf9858ba0ca64c2803a8c7d0156d32005d27))
- Limit cargo build parallelism to 4 jobs in [#598](https://github.com/agent-of-empires/agent-of-empires/pull/598) by [@njbrake](https://github.com/njbrake) ([`c10a66b`](https://github.com/agent-of-empires/agent-of-empires/commit/c10a66b81e5bf81a7411f0f4e6e5b1339daf2ffe))
- Apply volume_ignores to parent repo mount in worktree sessions in [#599](https://github.com/agent-of-empires/agent-of-empires/pull/599) by [@njbrake](https://github.com/njbrake) ([`967c2b8`](https://github.com/agent-of-empires/agent-of-empires/commit/967c2b8f8ea5ebf26161e9264572ab010f65392c))
- Resolve hooks from original project path in CLI workspace sessions in [#593](https://github.com/agent-of-empires/agent-of-empires/pull/593) by [@njbrake](https://github.com/njbrake) ([`184cdef`](https://github.com/agent-of-empires/agent-of-empires/commit/184cdeff48720d17dd63ccdca7cea1842a583883))
- Delegate input to branch picker when active in worktree config mode in [#600](https://github.com/agent-of-empires/agent-of-empires/pull/600) by [@njbrake](https://github.com/njbrake) ([`5f1d328`](https://github.com/agent-of-empires/agent-of-empires/commit/5f1d3283afdd4fc1ac7d2012d73829b450153ae2))
- Stop misclassifying idle OpenCode sessions as error in [#583](https://github.com/agent-of-empires/agent-of-empires/pull/583) by [@njbrake](https://github.com/njbrake) ([`70afd30`](https://github.com/agent-of-empires/agent-of-empires/commit/70afd30c9195775d1e61b31a588fd1a1a1289e7f))
- Exit cleanly when parent terminal dies instead of busy-looping in [#609](https://github.com/agent-of-empires/agent-of-empires/pull/609) by [@njbrake](https://github.com/njbrake) ([`e5cf622`](https://github.com/agent-of-empires/agent-of-empires/commit/e5cf62257a7d7049dafea0a4c65e01fb14839aa6))
- Prevent env var secrets from leaking into Docker argv in [#610](https://github.com/agent-of-empires/agent-of-empires/pull/610) by [@njbrake](https://github.com/njbrake) ([`ba70912`](https://github.com/agent-of-empires/agent-of-empires/commit/ba7091280317d260697da9aa9ccf20bd1904fe25))
- Prevent raw JSON resize messages from appearing in web terminal in [#616](https://github.com/agent-of-empires/agent-of-empires/pull/616) by [@njbrake](https://github.com/njbrake) ([`153d1f5`](https://github.com/agent-of-empires/agent-of-empires/commit/153d1f58c342c1bca6b432f4db131391f76d3ebd))
- **web:** Unify sidebar toggle behavior and mobile overlay patterns in [#620](https://github.com/agent-of-empires/agent-of-empires/pull/620) by [@njbrake](https://github.com/njbrake) ([`5a9a037`](https://github.com/agent-of-empires/agent-of-empires/commit/5a9a03717f73263d3ade500a62fb845023bb5c47))
- **web:** Offset spinner animations by session start time in [#627](https://github.com/agent-of-empires/agent-of-empires/pull/627) by [@njbrake](https://github.com/njbrake) ([`1f0aa3b`](https://github.com/agent-of-empires/agent-of-empires/commit/1f0aa3b7c610dc1f5268f19e3cf27765880f273c))
- **tui:** Offset spinner animations by session start time in [#629](https://github.com/agent-of-empires/agent-of-empires/pull/629) by [@njbrake](https://github.com/njbrake) ([`4c5201e`](https://github.com/agent-of-empires/agent-of-empires/commit/4c5201eb3ff308ec0d43feb39a9e7cd99eaa37a9))
- **tui:** Check creation results after event handling to prevent starvation in [#634](https://github.com/agent-of-empires/agent-of-empires/pull/634) by [@njbrake](https://github.com/njbrake) ([`68dfe8f`](https://github.com/agent-of-empires/agent-of-empires/commit/68dfe8f328a73eb30581bbc410925ac98d1f7669))
- **docs:** Add web dashboard nav entry and build-time nav validation in [#637](https://github.com/agent-of-empires/agent-of-empires/pull/637) by [@njbrake](https://github.com/njbrake) ([`bc20a87`](https://github.com/agent-of-empires/agent-of-empires/commit/bc20a87113e679b1c7a0da05998d8661bb94b847))
- **tui:** Settle terminal before tmux attach and redact secrets in logs in [#636](https://github.com/agent-of-empires/agent-of-empires/pull/636) by [@njbrake](https://github.com/njbrake) ([`aaff0c4`](https://github.com/agent-of-empires/agent-of-empires/commit/aaff0c4809ef6ca2d16f55e5a4b2efe9bb407eae))


### Features

- Add experimental web dashboard (aoe serve) in [#587](https://github.com/agent-of-empires/agent-of-empires/pull/587) by [@njbrake](https://github.com/njbrake) ([`15fa3a1`](https://github.com/agent-of-empires/agent-of-empires/commit/15fa3a1c279b1bd61196609f9457f06174d3dd8e))
- Web dashboard UI/UX with full TUI feature parity in [#588](https://github.com/agent-of-empires/agent-of-empires/pull/588) by [@njbrake](https://github.com/njbrake) ([`e59448c`](https://github.com/agent-of-empires/agent-of-empires/commit/e59448c2f16437c7c492c99219016cec1819931d))
- Include web dashboard in release binaries in [#590](https://github.com/agent-of-empires/agent-of-empires/pull/590) by [@njbrake](https://github.com/njbrake) ([`3c8db93`](https://github.com/agent-of-empires/agent-of-empires/commit/3c8db9348e9d1523f42e64e948114302085c1666))
- Replace icon with stacked terminal windows design in [#612](https://github.com/agent-of-empires/agent-of-empires/pull/612) by [@njbrake](https://github.com/njbrake) ([`13dca12`](https://github.com/agent-of-empires/agent-of-empires/commit/13dca129d2e9482d5660bb436a5b2487aaf3bd10))
- Redesign web dashboard with workspace-centric layout in [#607](https://github.com/agent-of-empires/agent-of-empires/pull/607) by [@njbrake](https://github.com/njbrake) ([`91d34bb`](https://github.com/agent-of-empires/agent-of-empires/commit/91d34bb9b2086a406d0181ea118c89399c7242ad))
- **web:** Polish dashboard UI with Geist fonts, neutral palette, and design fixes in [#617](https://github.com/agent-of-empires/agent-of-empires/pull/617) by [@njbrake](https://github.com/njbrake) ([`7fe0479`](https://github.com/agent-of-empires/agent-of-empires/commit/7fe04798718ade7331ddd192f9e6aae352305612))
- **web:** Group sidebar sessions by repository in [#619](https://github.com/agent-of-empires/agent-of-empires/pull/619) by [@njbrake](https://github.com/njbrake) ([`cb7ee18`](https://github.com/agent-of-empires/agent-of-empires/commit/cb7ee184b9931d7a0ab8272eca9c67335a810e29))
- Replace static status icons with animated rattles spinners in [#623](https://github.com/agent-of-empires/agent-of-empires/pull/623) by [@njbrake](https://github.com/njbrake) ([`d39be5a`](https://github.com/agent-of-empires/agent-of-empires/commit/d39be5a4a92343295089f941a4e0290ce91ccdb2))
- Harden web auth with Cloudflare Tunnel, rate limiting, and device tracking in [#621](https://github.com/agent-of-empires/agent-of-empires/pull/621) by [@njbrake](https://github.com/njbrake) ([`b47e4fe`](https://github.com/agent-of-empires/agent-of-empires/commit/b47e4fe2bb39c707b3550e17bdca14b30efc7d4a))
- Support user-defined custom agents in config in [#628](https://github.com/agent-of-empires/agent-of-empires/pull/628) by [@njbrake](https://github.com/njbrake) ([`a16acf0`](https://github.com/agent-of-empires/agent-of-empires/commit/a16acf037d91e1acf5acdcc67a1aaffcaf2ae763))
- **web:** Session creation, dashboard, and sidebar redesign in [#630](https://github.com/agent-of-empires/agent-of-empires/pull/630) by [@njbrake](https://github.com/njbrake) ([`5d02264`](https://github.com/agent-of-empires/agent-of-empires/commit/5d022645b0b9be83648bf3ec1688508482e62940))
- **tui:** Allow force-removing sessions stuck in deleting state in [#631](https://github.com/agent-of-empires/agent-of-empires/pull/631) by [@njbrake](https://github.com/njbrake) ([`a4e8690`](https://github.com/agent-of-empires/agent-of-empires/commit/a4e86906ddeacc71bf7aed400a919eb8b3eceada))


### Other

- Update README.md by [@njbrake](https://github.com/njbrake) ([`b5c49f9`](https://github.com/agent-of-empires/agent-of-empires/commit/b5c49f970e8cbdb8d98ad93d69d17d9cf87ecc4f))
- Update AGENTS.md by [@njbrake](https://github.com/njbrake) ([`8af3a28`](https://github.com/agent-of-empires/agent-of-empires/commit/8af3a283d5cafb5044d733b787e7b35e823f5852))
- Update README to improve project description by [@njbrake](https://github.com/njbrake) ([`1f251cc`](https://github.com/agent-of-empires/agent-of-empires/commit/1f251cc4cc725d61fedb3855ca485267b627c33b))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.1.0...v1.2.0
## [1.1.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.1.0) - 2026-04-06



### Bug Fixes

- Skip opencode SQLite database during sandbox config sync in [#584](https://github.com/agent-of-empires/agent-of-empires/pull/584) by [@njbrake](https://github.com/njbrake) ([`ba2614a`](https://github.com/agent-of-empires/agent-of-empires/commit/ba2614ab69b847548ce3036267d486f7b2c07e04))


### Features

- Add scroll indicators to home navigation list in [#579](https://github.com/agent-of-empires/agent-of-empires/pull/579) by [@hansonkim](https://github.com/hansonkim) ([`530b843`](https://github.com/agent-of-empires/agent-of-empires/commit/530b84385a863b0edc7036b5c6797c829d569a17))
- Add settl (Settlers of Catan) as a supported launch in [#581](https://github.com/agent-of-empires/agent-of-empires/pull/581) by [@njbrake](https://github.com/njbrake) ([`c47035d`](https://github.com/agent-of-empires/agent-of-empires/commit/c47035d9627f8da92c72556e9cbea89e64401820))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.0.2...v1.1.0
## [1.0.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.0.2) - 2026-04-03



### Bug Fixes

- Accept string or array for Vec<String> config fields in [#562](https://github.com/agent-of-empires/agent-of-empires/pull/562) by [@njbrake](https://github.com/njbrake) ([`b526cbd`](https://github.com/agent-of-empires/agent-of-empires/commit/b526cbd370ff269041565acaf5431394e2630117))
- Stop misclassifying custom command sessions as Error in [#565](https://github.com/agent-of-empires/agent-of-empires/pull/565) by [@njbrake](https://github.com/njbrake) ([`9522e59`](https://github.com/agent-of-empires/agent-of-empires/commit/9522e59534da0ae52c90837c15e592faee05fc08))
- Rewrite Claude plugin paths in sandbox in [#566](https://github.com/agent-of-empires/agent-of-empires/pull/566) by [@zerone0x](https://github.com/zerone0x) ([`a042df3`](https://github.com/agent-of-empires/agent-of-empires/commit/a042df350fb71dadd527a618f88bb886376d5079))
- Use resolve_config_with_repo so repo-level config overrides are respected in [#569](https://github.com/agent-of-empires/agent-of-empires/pull/569) by [@njbrake](https://github.com/njbrake) ([`925ab5a`](https://github.com/agent-of-empires/agent-of-empires/commit/925ab5a7b5ad0a4b72cdf0f87b0718e17f32218e))


### Features

- Guard against supply chain attacks with cargo-deny in [#563](https://github.com/agent-of-empires/agent-of-empires/pull/563) by [@njbrake](https://github.com/njbrake) ([`33275ca`](https://github.com/agent-of-empires/agent-of-empires/commit/33275ca4a374b433bb1be116b36063ad2ee9f355))
- Rename Group In Place in [#567](https://github.com/agent-of-empires/agent-of-empires/pull/567) by [@metal-gabe](https://github.com/metal-gabe) ([`34ec9c6`](https://github.com/agent-of-empires/agent-of-empires/commit/34ec9c64ab1db12a263ecb9b1b99aec70d77c816))
- Add on_destroy hook for session teardown in [#574](https://github.com/agent-of-empires/agent-of-empires/pull/574) by [@njbrake](https://github.com/njbrake) ([`760bf5a`](https://github.com/agent-of-empires/agent-of-empires/commit/760bf5a3f3b30d03da11e24f4f280f69b97c2a63))


### Other

- Fix links in the documentation section of README in [#570](https://github.com/agent-of-empires/agent-of-empires/pull/570) by [@UnknownPlatypus](https://github.com/UnknownPlatypus) ([`f548ba3`](https://github.com/agent-of-empires/agent-of-empires/commit/f548ba3793a752e93db4b8783c6a1cfda83b41d9))



### New Contributors

- [@UnknownPlatypus](https://github.com/UnknownPlatypus) made their first contribution in [#570](https://github.com/agent-of-empires/agent-of-empires/pull/570)
- [@zerone0x](https://github.com/zerone0x) made their first contribution in [#566](https://github.com/agent-of-empires/agent-of-empires/pull/566)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.0.1...v1.0.2
## [1.0.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.0.1) - 2026-03-31



### Bug Fixes

- Handle SIGHUP/SIGTERM to prevent PTY leak on terminal close in [#543](https://github.com/agent-of-empires/agent-of-empires/pull/543) by [@njbrake](https://github.com/njbrake) ([`f1b5751`](https://github.com/agent-of-empires/agent-of-empires/commit/f1b5751bdd41cb43ddcdccc8865edde3567aa9a6))
- Periodic sandbox credential refresh to prevent mid-session 401s in [#540](https://github.com/agent-of-empires/agent-of-empires/pull/540) by [@fshot](https://github.com/fshot) ([`61f971e`](https://github.com/agent-of-empires/agent-of-empires/commit/61f971ed47244f686efa66439bfd2a77e7695e16))
- Enable bracketed paste for TUI text input dialogs in [#555](https://github.com/agent-of-empires/agent-of-empires/pull/555) by [@njbrake](https://github.com/njbrake) ([`518eee7`](https://github.com/agent-of-empires/agent-of-empires/commit/518eee71f33434992db873be1438c6d378ba1ffc))
- Apply repo-level sandbox config to containers, rename .aoe to .agent-of-empires in [#558](https://github.com/agent-of-empires/agent-of-empires/pull/558) by [@njbrake](https://github.com/njbrake) ([`5e94abf`](https://github.com/agent-of-empires/agent-of-empires/commit/5e94abf47e20b8be22da8f01093080c744564e34))


### Features

- Add agent_status_hooks setting to disable hook installation in [#544](https://github.com/agent-of-empires/agent-of-empires/pull/544) by [@njbrake](https://github.com/njbrake) ([`f62dc7b`](https://github.com/agent-of-empires/agent-of-empires/commit/f62dc7b43fff2ca27ffbfe50638d654dfe76c5ef))
- Add Factory Droid CLI as a supported agent in [#546](https://github.com/agent-of-empires/agent-of-empires/pull/546) by [@njbrake](https://github.com/njbrake) ([`8b7b02b`](https://github.com/agent-of-empires/agent-of-empires/commit/8b7b02b26cd6afcb99783e9fd2b704e481808ad5))
- Custom theme support via TOML files in [#556](https://github.com/agent-of-empires/agent-of-empires/pull/556) by [@njbrake](https://github.com/njbrake) ([`a91846c`](https://github.com/agent-of-empires/agent-of-empires/commit/a91846c763a9450f5bdf2325045dfc13e78b5b62))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v1.0.0...v1.0.1
## [1.0.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v1.0.0) - 2026-03-26



### Bug Fixes

- Trust hook status over shell detection in attach_session in [#532](https://github.com/agent-of-empires/agent-of-empires/pull/532) by [@fshot](https://github.com/fshot) ([`f9f588e`](https://github.com/agent-of-empires/agent-of-empires/commit/f9f588e6ef5f40402acb7b2b8f54f0313b084aa9))
- Strip ANSI codes before status detection to fix false Running/Idle in [#533](https://github.com/agent-of-empires/agent-of-empires/pull/533) by [@gdw2vs](https://github.com/gdw2vs) ([`5fc7666`](https://github.com/agent-of-empires/agent-of-empires/commit/5fc76666aa8b9ab5baf2f2da0825ec0984b4a734))
- Use single-quote escaping for custom sandbox instructions in [#535](https://github.com/agent-of-empires/agent-of-empires/pull/535) by [@njbrake](https://github.com/njbrake) ([`5e5066a`](https://github.com/agent-of-empires/agent-of-empires/commit/5e5066a0be4bdc6b8831d3dbb253e1f923943aa9))


### Features

- Widen send message popup to 80% of terminal width in [#530](https://github.com/agent-of-empires/agent-of-empires/pull/530) by [@njbrake](https://github.com/njbrake) ([`6e32fbf`](https://github.com/agent-of-empires/agent-of-empires/commit/6e32fbf0bb8ab91690effc68f9a642b79c44c177))
- Add bun and pnpm to dev sandbox image in [#536](https://github.com/agent-of-empires/agent-of-empires/pull/536) by [@fshot](https://github.com/fshot) ([`034972e`](https://github.com/agent-of-empires/agent-of-empires/commit/034972e6d17aeb9423af662ede318677f5bb2cbc))


### Performance

- Optimize status poller with batched metadata and adaptive polling in [#534](https://github.com/agent-of-empires/agent-of-empires/pull/534) by [@njbrake](https://github.com/njbrake) ([`26c61bf`](https://github.com/agent-of-empires/agent-of-empires/commit/26c61bf74388c704c88ff86eba8f5b06ca50464e))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.18.1...v1.0.0
## [0.18.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.18.1) - 2026-03-24



### Bug Fixes

- Update root social preview with new logo in [#512](https://github.com/agent-of-empires/agent-of-empires/pull/512) by [@njbrake](https://github.com/njbrake) ([`382ddeb`](https://github.com/agent-of-empires/agent-of-empires/commit/382ddeb43b80efff886aaca5df07e055354871ec))
- Add light mode override for text-gray-200 in header nav links in [#514](https://github.com/agent-of-empires/agent-of-empires/pull/514) by [@njbrake](https://github.com/njbrake) ([`11c78e5`](https://github.com/agent-of-empires/agent-of-empires/commit/11c78e5a283257b4fe34fbe60c3c54b3f2ec41aa))
- Validate agent override entries in settings TUI in [#516](https://github.com/agent-of-empires/agent-of-empires/pull/516) by [@njbrake](https://github.com/njbrake) ([`aeaf22e`](https://github.com/agent-of-empires/agent-of-empires/commit/aeaf22e4ca3f693247cd8aec6dc909430e609307))
- Status bar respects user-selected theme in [#518](https://github.com/agent-of-empires/agent-of-empires/pull/518) by [@njbrake](https://github.com/njbrake) ([`bbcf4fb`](https://github.com/agent-of-empires/agent-of-empires/commit/bbcf4fbbcf891f5e5da8e85f63e27b561b973146))
- Support Shift+Enter for newlines in send message dialog in [#519](https://github.com/agent-of-empires/agent-of-empires/pull/519) by [@njbrake](https://github.com/njbrake) ([`2fbbdab`](https://github.com/agent-of-empires/agent-of-empires/commit/2fbbdabd107219f81f0346dd4725a9ed35e2d3d9))
- Subscribe to ElicitationResult hook to unstick waiting status in [#524](https://github.com/agent-of-empires/agent-of-empires/pull/524) by [@njbrake](https://github.com/njbrake) ([`031cbe9`](https://github.com/agent-of-empires/agent-of-empires/commit/031cbe9a26273d1311aa715aaf09889486e75d56))
- Prevent 'q' from quitting TUI while search is active in [#529](https://github.com/agent-of-empires/agent-of-empires/pull/529) by [@njbrake](https://github.com/njbrake) ([`c1313f2`](https://github.com/agent-of-empires/agent-of-empires/commit/c1313f20084d8327ec99e4344387c525f20b1e56))


### Features

- Responsive list panel width on small terminals in [#505](https://github.com/agent-of-empires/agent-of-empires/pull/505) by [@njbrake](https://github.com/njbrake) ([`30f5930`](https://github.com/agent-of-empires/agent-of-empires/commit/30f593044a6ee615ebc42dc95ec53ae1e4983bce))
- Empire theme + rounded borders + panel padding in [#510](https://github.com/agent-of-empires/agent-of-empires/pull/510) by [@njbrake](https://github.com/njbrake) ([`7fd5790`](https://github.com/agent-of-empires/agent-of-empires/commit/7fd57902fb7a92d8d46d08aafe22d44bd6644f70))
- Apply design system to website in [#511](https://github.com/agent-of-empires/agent-of-empires/pull/511) by [@njbrake](https://github.com/njbrake) ([`45f6146`](https://github.com/agent-of-empires/agent-of-empires/commit/45f614667065e06f39e228459ced65ba1cfe7964))
- Add Shift+T shortcut to attach terminal from any view in [#517](https://github.com/agent-of-empires/agent-of-empires/pull/517) by [@njbrake](https://github.com/njbrake) ([`6ee9efb`](https://github.com/agent-of-empires/agent-of-empires/commit/6ee9efb3dfd05dec2487e2068c8800fa4c29446c))
- Support group rename from TUI in [#509](https://github.com/agent-of-empires/agent-of-empires/pull/509) by [@hansonkim](https://github.com/hansonkim) ([`25a46ab`](https://github.com/agent-of-empires/agent-of-empires/commit/25a46abea851c9c040c263e412fc0b056213a5d9))
- Embed YouTube channel uploads playlist with subscribe button in [#522](https://github.com/agent-of-empires/agent-of-empires/pull/522) by [@njbrake](https://github.com/njbrake) ([`650c0e1`](https://github.com/agent-of-empires/agent-of-empires/commit/650c0e1615156c49249348211b03a9c1e78023ce))
- Put profile and tool on the same row in Preview pane in [#527](https://github.com/agent-of-empires/agent-of-empires/pull/527) by [@njbrake](https://github.com/njbrake) ([`269c8cc`](https://github.com/agent-of-empires/agent-of-empires/commit/269c8cce5b176260f272223d2181a72a148d4e05))


### Other

- New logo, social preview, guides migration, dark mode readability in [#513](https://github.com/agent-of-empires/agent-of-empires/pull/513) by [@njbrake](https://github.com/njbrake) ([`35c2e5c`](https://github.com/agent-of-empires/agent-of-empires/commit/35c2e5cb37e2fc88d428f3b23906bf9fd2212475))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.18.0...v0.18.1
## [0.18.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.18.0) - 2026-03-21



### Bug Fixes

- Correct terminal preview info_height off-by-one (#485) in [#490](https://github.com/agent-of-empires/agent-of-empires/pull/490) by [@njbrake](https://github.com/njbrake) ([`665282a`](https://github.com/agent-of-empires/agent-of-empires/commit/665282ae510d370730c68724caa83881c74f6d35))
- Target pane 0 explicitly to avoid false-dead detection on split panes in [#489](https://github.com/agent-of-empires/agent-of-empires/pull/489) by [@patjlm](https://github.com/patjlm) ([`c0d7406`](https://github.com/agent-of-empires/agent-of-empires/commit/c0d74060333e2608cafe46571c126566bf426464))


### Features

- Send message to agent from TUI without attaching in [#502](https://github.com/agent-of-empires/agent-of-empires/pull/502) by [@njbrake](https://github.com/njbrake) ([`b23dda2`](https://github.com/agent-of-empires/agent-of-empires/commit/b23dda2c9f698224099aff8b35428c0cb66cb5bf))



### New Contributors

- [@patjlm](https://github.com/patjlm) made their first contribution in [#489](https://github.com/agent-of-empires/agent-of-empires/pull/489)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.17.1...v0.18.0
## [0.17.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.17.1) - 2026-03-20



### Bug Fixes

- Trust hook status over shell detection for wrapper scripts in [#480](https://github.com/agent-of-empires/agent-of-empires/pull/480) by [@njbrake](https://github.com/njbrake) ([`fc3b52f`](https://github.com/agent-of-empires/agent-of-empires/commit/fc3b52f552126b6b4631956c3f3e23a9df0c3ee1))
- Bare repo misidentified when parent has a spurious .git/ directory in [#484](https://github.com/agent-of-empires/agent-of-empires/pull/484) by [@gdw2vs](https://github.com/gdw2vs) ([`64fc6c1`](https://github.com/agent-of-empires/agent-of-empires/commit/64fc6c1a443be2579ab6e00fe04cebbad1eef22d))
- Preserve tmux ANSI colors in preview capture in [#483](https://github.com/agent-of-empires/agent-of-empires/pull/483) by [@SuatBabatan](https://github.com/SuatBabatan) ([`77e509e`](https://github.com/agent-of-empires/agent-of-empires/commit/77e509ea7e4b4182e107810fa261bfc3eb90297d))
- Make OpenCode config dir writable in sandbox containers in [#487](https://github.com/agent-of-empires/agent-of-empires/pull/487) by [@njbrake](https://github.com/njbrake) ([`c0d9aae`](https://github.com/agent-of-empires/agent-of-empires/commit/c0d9aae26ab80bb67777c1a06f2b1a2843bedd53))


### Features

- Multi-repo workspace support in [#455](https://github.com/agent-of-empires/agent-of-empires/pull/455) by [@njbrake](https://github.com/njbrake) ([`6b325d5`](https://github.com/agent-of-empires/agent-of-empires/commit/6b325d523d5ec197a50c6fba4beb7f45d097783b))
- Pre-filled New Session Dialog from selection (N key) in [#481](https://github.com/agent-of-empires/agent-of-empires/pull/481) by [@njbrake](https://github.com/njbrake) ([`beb9427`](https://github.com/agent-of-empires/agent-of-empires/commit/beb9427045f45dee66a6ec1346f1f48a34175576))



### New Contributors

- [@SuatBabatan](https://github.com/SuatBabatan) made their first contribution in [#483](https://github.com/agent-of-empires/agent-of-empires/pull/483)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.17.0...v0.17.1
## [0.17.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.17.0) - 2026-03-18



### Bug Fixes

- Resolve clawhub publish path with space in bun global directory in [#448](https://github.com/agent-of-empires/agent-of-empires/pull/448) by [@njbrake](https://github.com/njbrake) ([`0209fb7`](https://github.com/agent-of-empires/agent-of-empires/commit/0209fb73cc8910bd66295a2c090f7d7113e2fc98))
- Route all HomeView instance mutations through helpers in [#415](https://github.com/agent-of-empires/agent-of-empires/pull/415) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3d92b79`](https://github.com/agent-of-empires/agent-of-empires/commit/3d92b791e5fa05ab1e63a31bad1e5189bed0fff2))
- Avoid blocking Docker call on main thread during sandbox creation in [#451](https://github.com/agent-of-empires/agent-of-empires/pull/451) by [@fshot](https://github.com/fshot) ([`778eb8b`](https://github.com/agent-of-empires/agent-of-empires/commit/778eb8b36b70a535c6d4767f57779bd0645faf6d))
- Handle sandbox worktree deletion on macOS Docker Desktop in [#471](https://github.com/agent-of-empires/agent-of-empires/pull/471) by [@njbrake](https://github.com/njbrake) ([`e759859`](https://github.com/agent-of-empires/agent-of-empires/commit/e7598598592c214739c991419dc78386d0097dd6))
- Remove misleading managed status from session preview in [#475](https://github.com/agent-of-empires/agent-of-empires/pull/475) by [@njbrake](https://github.com/njbrake) ([`6134dd3`](https://github.com/agent-of-empires/agent-of-empires/commit/6134dd30a1edf2f10210f134957495f4aa4ca722))
- Quote env var values in yolo mode to prevent shell expansion in [#478](https://github.com/agent-of-empires/agent-of-empires/pull/478) by [@jerome-benoit](https://github.com/jerome-benoit) ([`1b651e3`](https://github.com/agent-of-empires/agent-of-empires/commit/1b651e3e21346f4eaf42d10689c6280af21b7868))


### Features

- Add ls alias to group list and worktree list subcommands in [#452](https://github.com/agent-of-empires/agent-of-empires/pull/452) by [@roysha1](https://github.com/roysha1) ([`cbeecee`](https://github.com/agent-of-empires/agent-of-empires/commit/cbeecee5970e56d2b4058f19b1b08217eace1824))
- Remove collapsible profile headers in all-profiles view in [#454](https://github.com/agent-of-empires/agent-of-empires/pull/454) by [@njbrake](https://github.com/njbrake) ([`0c103ac`](https://github.com/agent-of-empires/agent-of-empires/commit/0c103acd8be13fa3a56e8d7d5afa9b5bf5e45d0f))



### New Contributors

- [@roysha1](https://github.com/roysha1) made their first contribution in [#452](https://github.com/agent-of-empires/agent-of-empires/pull/452)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.16.1...v0.17.0
## [0.16.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.16.1) - 2026-03-12



### Bug Fixes

- Update oven-sh/setup-bun SHA to valid commit in [#444](https://github.com/agent-of-empires/agent-of-empires/pull/444) by [@njbrake](https://github.com/njbrake) ([`9c9eef4`](https://github.com/agent-of-empires/agent-of-empires/commit/9c9eef4b5bfedb3dafa085a8a995d5cdf54b8d6f))
- Clawhub publish workaround + ClawHub badge in [#445](https://github.com/agent-of-empires/agent-of-empires/pull/445) by [@njbrake](https://github.com/njbrake) ([`b3130e3`](https://github.com/agent-of-empires/agent-of-empires/commit/b3130e3980f3634b124067f7256d87c3164c39f2))
- Use ^ to target first tmux pane regardless of base-index in [#447](https://github.com/agent-of-empires/agent-of-empires/pull/447) by [@gdw2vs](https://github.com/gdw2vs) ([`552db36`](https://github.com/agent-of-empires/agent-of-empires/commit/552db361fa4e244e3f003a78591317f13160a747))


### Features

- Add support for GitHub Copilot CLI in [#434](https://github.com/agent-of-empires/agent-of-empires/pull/434) by [@nakashon](https://github.com/nakashon) ([`ae12d0d`](https://github.com/agent-of-empires/agent-of-empires/commit/ae12d0de596549108e6e426525ce4c9993e2bb24))



### New Contributors

- [@gdw2vs](https://github.com/gdw2vs) made their first contribution in [#447](https://github.com/agent-of-empires/agent-of-empires/pull/447)
- [@nakashon](https://github.com/nakashon) made their first contribution in [#434](https://github.com/agent-of-empires/agent-of-empires/pull/434)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.16.0...v0.16.1
## [0.16.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.16.0) - 2026-03-12



### Features

- Add acknowledgment dialog for first-time agent hook installation in [#441](https://github.com/agent-of-empires/agent-of-empires/pull/441) by [@njbrake](https://github.com/njbrake) ([`ee113c0`](https://github.com/agent-of-empires/agent-of-empires/commit/ee113c0994663bae1ead829ecc5a06cb01789da4))
- Unified all-profiles TUI view in [#427](https://github.com/agent-of-empires/agent-of-empires/pull/427) by [@fshot](https://github.com/fshot) ([`a67cb52`](https://github.com/agent-of-empires/agent-of-empires/commit/a67cb52dad3bd39335684eade904f06b406383e9))
- Add session capture command and OpenClaw skill in [#442](https://github.com/agent-of-empires/agent-of-empires/pull/442) by [@njbrake](https://github.com/njbrake) ([`e09edc3`](https://github.com/agent-of-empires/agent-of-empires/commit/e09edc39bf53291988f52cc486b42b6f5a50771c))
- Add session capture, OpenClaw skill, and ClawHub publish in [#443](https://github.com/agent-of-empires/agent-of-empires/pull/443) by [@njbrake](https://github.com/njbrake) ([`f8233ee`](https://github.com/agent-of-empires/agent-of-empires/commit/f8233eea45f7eed758f1b2a558508bda94e74949))



### New Contributors

- [@fshot](https://github.com/fshot) made their first contribution in [#427](https://github.com/agent-of-empires/agent-of-empires/pull/427)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.15.2...v0.16.0
## [0.15.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.15.2) - 2026-03-12



### Bug Fixes

- Respect default_tool and yolo_mode_default config in aoe add (#408) in [#418](https://github.com/agent-of-empires/agent-of-empires/pull/418) by [@jerome-benoit](https://github.com/jerome-benoit) ([`8cd7804`](https://github.com/agent-of-empires/agent-of-empires/commit/8cd7804a179219d0c2ccd4463543a5641b79308f))
- Use $SHELL instead of hardcoded bash for agent launch and hook execution in [#426](https://github.com/agent-of-empires/agent-of-empires/pull/426) by [@jerome-benoit](https://github.com/jerome-benoit) ([`f064a50`](https://github.com/agent-of-empires/agent-of-empires/commit/f064a503e42b2901093836226b39c3d727d8e154))
- Correct inner_width calculation in profile picker error wrapping in [#416](https://github.com/agent-of-empires/agent-of-empires/pull/416) by [@jerome-benoit](https://github.com/jerome-benoit) ([`4e5a5d5`](https://github.com/agent-of-empires/agent-of-empires/commit/4e5a5d58a727f9f635579fdbe189b64103371732))
- Rename tmux session before mutating instance title in [#432](https://github.com/agent-of-empires/agent-of-empires/pull/432) by [@njbrake](https://github.com/njbrake) ([`4b18f60`](https://github.com/agent-of-empires/agent-of-empires/commit/4b18f60011c826bce3d4a5712fe1963f0c41546b))
- Target window 0 pane 0 in tmux health checks to prevent session kills in [#440](https://github.com/agent-of-empires/agent-of-empires/pull/440) by [@njbrake](https://github.com/njbrake) ([`f8fc8d0`](https://github.com/agent-of-empires/agent-of-empires/commit/f8fc8d0e965f262f6f9d8a658ef70178f067f10f))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.15.0...v0.15.2
## [0.15.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.15.0) - 2026-03-10



### Bug Fixes

- Restart dead panes in [#383](https://github.com/agent-of-empires/agent-of-empires/pull/383) by [@njbrake](https://github.com/njbrake) ([`170ebb7`](https://github.com/agent-of-empires/agent-of-empires/commit/170ebb7ad4ae03499e3b994aa61ba03061d42218))
- Detect shell panes restored by tmux-resurrect and relaunch agent in [#386](https://github.com/agent-of-empires/agent-of-empires/pull/386) by [@jerome-benoit](https://github.com/jerome-benoit) ([`1dd2bcc`](https://github.com/agent-of-empires/agent-of-empires/commit/1dd2bccf2e8a810e873e98c7d52dff05e3ee950d))
- Preserve relative path structure for sibling worktree container mounts in [#395](https://github.com/agent-of-empires/agent-of-empires/pull/395) by [@njbrake](https://github.com/njbrake) ([`208cac0`](https://github.com/agent-of-empires/agent-of-empires/commit/208cac034d96531d1adb1e05e4c42c1207061524))
- Prevent global setting changes from silently clearing profile overrides in [#396](https://github.com/agent-of-empires/agent-of-empires/pull/396) by [@njbrake](https://github.com/njbrake) ([`2206c4b`](https://github.com/agent-of-empires/agent-of-empires/commit/2206c4b4a689f5ad07cf8bc69731902d5f5f33ec))
- Aoe add now respects config-driven agent_extra_args and agent_command_override in [#397](https://github.com/agent-of-empires/agent-of-empires/pull/397) by [@njbrake](https://github.com/njbrake) ([`5b06d36`](https://github.com/agent-of-empires/agent-of-empires/commit/5b06d360657f4d5a7ca466fd70454122437d9cc9))
- Restore absolute gitdir path before worktree removal in [#400](https://github.com/agent-of-empires/agent-of-empires/pull/400) by [@njbrake](https://github.com/njbrake) ([`ee9c485`](https://github.com/agent-of-empires/agent-of-empires/commit/ee9c485a07648bb8290d4dd666f00f3eeef56431))
- Use env to pass inline env vars with exec on macOS bash 3.2 in [#403](https://github.com/agent-of-empires/agent-of-empires/pull/403) by [@alepar](https://github.com/alepar) ([`385d1d9`](https://github.com/agent-of-empires/agent-of-empires/commit/385d1d9e6d1e6402c6d6c395489e83d651a41b45))
- Scope remain-on-exit to pane level to avoid bleeding into non-aoe panes in [#402](https://github.com/agent-of-empires/agent-of-empires/pull/402) by [@alepar](https://github.com/alepar) ([`9e346d3`](https://github.com/agent-of-empires/agent-of-empires/commit/9e346d3b920f658e99e589e2281353d4fab85b6d))
- Delete sandbox worktree contents via container to avoid permission denied in [#405](https://github.com/agent-of-empires/agent-of-empires/pull/405) by [@njbrake](https://github.com/njbrake) ([`c7b97e9`](https://github.com/agent-of-empires/agent-of-empires/commit/c7b97e9afdfee2be603056a10e3dd1a4f6f2f987))
- Hook exits cleanly for non-AoE Claude instances in [#413](https://github.com/agent-of-empires/agent-of-empires/pull/413) by [@njbrake](https://github.com/njbrake) ([`54aa34f`](https://github.com/agent-of-empires/agent-of-empires/commit/54aa34f2bb03df423f483af22cf475c8533ceafc))
- Replace time-based hook staleness with process-aware liveness checks in [#424](https://github.com/agent-of-empires/agent-of-empires/pull/424) by [@njbrake](https://github.com/njbrake) ([`72fccc9`](https://github.com/agent-of-empires/agent-of-empires/commit/72fccc9b42f8d4452036425078d5552420b687b5))


### Features

- Add weekly codebase review workflow in [#388](https://github.com/agent-of-empires/agent-of-empires/pull/388) by [@njbrake](https://github.com/njbrake) ([`95725e9`](https://github.com/agent-of-empires/agent-of-empires/commit/95725e9367ce0570f4e9db68cfb34dc74992d5a4))
- Hook-based status detection for Claude Code and Cursor in [#390](https://github.com/agent-of-empires/agent-of-empires/pull/390) by [@njbrake](https://github.com/njbrake) ([`7e9f36d`](https://github.com/agent-of-empires/agent-of-empires/commit/7e9f36d5c8774c5e80c25545a11a7d71015bede9))
- Profile picker dialog for P key (#365) in [#384](https://github.com/agent-of-empires/agent-of-empires/pull/384) by [@hansonkim](https://github.com/hansonkim) ([`e565423`](https://github.com/agent-of-empires/agent-of-empires/commit/e565423318e04c433f8c4559cce547a9ac540326))
- Only mount active tool's config into sandbox containers in [#398](https://github.com/agent-of-empires/agent-of-empires/pull/398) by [@njbrake](https://github.com/njbrake) ([`782b4be`](https://github.com/agent-of-empires/agent-of-empires/commit/782b4bea4cb95d6f2aecc869aad0fb64d4b33b5b))
- Add pi.dev coding agent support in [#411](https://github.com/agent-of-empires/agent-of-empires/pull/411) by [@nirok80](https://github.com/nirok80) ([`91f4ce4`](https://github.com/agent-of-empires/agent-of-empires/commit/91f4ce4ff1c85362aecf9c1af1298bb274246b52))



### New Contributors

- [@alepar](https://github.com/alepar) made their first contribution in [#402](https://github.com/agent-of-empires/agent-of-empires/pull/402)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.14.0...v0.15.0
## [0.14.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.14.0) - 2026-03-05



### Bug Fixes

- Unify environment and environment_values into single config in [#369](https://github.com/agent-of-empires/agent-of-empires/pull/369) by [@njbrake](https://github.com/njbrake) ([`a66a4cc`](https://github.com/agent-of-empires/agent-of-empires/commit/a66a4cc08575d664430f8e5116a3c2d9d79ac5e2))
- Prevent ancestor git repo from being mounted into container in [#376](https://github.com/agent-of-empires/agent-of-empires/pull/376) by [@njbrake](https://github.com/njbrake) ([`a408bc8`](https://github.com/agent-of-empires/agent-of-empires/commit/a408bc88f7606d5b47a6ef209c4c26acbe82487e))


### Features

- Offer to create non-existent directory on session submit in [#362](https://github.com/agent-of-empires/agent-of-empires/pull/362) by [@njbrake](https://github.com/njbrake) ([`72f0950`](https://github.com/agent-of-empires/agent-of-empires/commit/72f09505ed6fe1a96a84e2cb057e3c6563b7f28d))
- Add group name autocomplete in new session and rename dialogs in [#359](https://github.com/agent-of-empires/agent-of-empires/pull/359) by [@hansonkim](https://github.com/hansonkim) ([`f677811`](https://github.com/agent-of-empires/agent-of-empires/commit/f6778117a088e3bf24223977dc8413bb3ba7b984))
- Add profile picker and collapse sandbox options in new session dialog in [#367](https://github.com/agent-of-empires/agent-of-empires/pull/367) by [@njbrake](https://github.com/njbrake) ([`6f21eef`](https://github.com/agent-of-empires/agent-of-empires/commit/6f21eef010b271df042329a861a24a0e5dc95f7f))
- Remove git lfs in [#370](https://github.com/agent-of-empires/agent-of-empires/pull/370) by [@njbrake](https://github.com/njbrake) ([`b09f23c`](https://github.com/agent-of-empires/agent-of-empires/commit/b09f23c34edc74e5162dae918a64e59b9ef4cafa))
- Settings TUI UX improvements in [#372](https://github.com/agent-of-empires/agent-of-empires/pull/372) by [@njbrake](https://github.com/njbrake) ([`f5980c9`](https://github.com/agent-of-empires/agent-of-empires/commit/f5980c9ddf9e81fc5d3f47e532ab38d03aab573a))
- Resilient session handling for custom commands in [#373](https://github.com/agent-of-empires/agent-of-empires/pull/373) by [@njbrake](https://github.com/njbrake) ([`0d6c34a`](https://github.com/agent-of-empires/agent-of-empires/commit/0d6c34aaf9ebb60b605250608d697d71dcee1df3))


### Other

- Apple container fix in [#377](https://github.com/agent-of-empires/agent-of-empires/pull/377) by [@lgmars](https://github.com/lgmars) ([`cf05548`](https://github.com/agent-of-empires/agent-of-empires/commit/cf055484a1089c3119aac1a4179277bf084606cd))



### New Contributors

- [@lgmars](https://github.com/lgmars) made their first contribution in [#377](https://github.com/agent-of-empires/agent-of-empires/pull/377)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.13.3...v0.14.0
## [0.13.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.13.3) - 2026-03-04



### Bug Fixes

- Handle bare repos where HEAD points to non-existent branch in [#361](https://github.com/agent-of-empires/agent-of-empires/pull/361) by [@njbrake](https://github.com/njbrake) ([`cca49a3`](https://github.com/agent-of-empires/agent-of-empires/commit/cca49a36de2e1dfcb59805864821336fa2e0c9de))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.13.2...v0.13.3
## [0.13.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.13.2) - 2026-03-03



### Bug Fixes

- Update documentation links to use /docs/ and canonical URLs in [#351](https://github.com/agent-of-empires/agent-of-empires/pull/351) by [@gavmor](https://github.com/gavmor) ([`cbd83fa`](https://github.com/agent-of-empires/agent-of-empires/commit/cbd83fa0e45fbe68a42e0625e6d93f78ff6f08ed))
- Mount common parent for non-bare repo worktrees in sandbox in [#357](https://github.com/agent-of-empires/agent-of-empires/pull/357) by [@njbrake](https://github.com/njbrake) ([`6c78656`](https://github.com/agent-of-empires/agent-of-empires/commit/6c786568cda2c9d5c350547d87ee4da7eef0b39a))


### Features

- A sort ordering system for the session list in [#312](https://github.com/agent-of-empires/agent-of-empires/pull/312) by [@metal-gabe](https://github.com/metal-gabe) ([`332bac0`](https://github.com/agent-of-empires/agent-of-empires/commit/332bac01f77d2351051c50dd75a9b4b9a88e3fe2))



### New Contributors

- [@metal-gabe](https://github.com/metal-gabe) made their first contribution in [#312](https://github.com/agent-of-empires/agent-of-empires/pull/312)
- [@gavmor](https://github.com/gavmor) made their first contribution in [#351](https://github.com/agent-of-empires/agent-of-empires/pull/351)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.13.1...v0.13.2
## [0.13.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.13.1) - 2026-03-01



### Bug Fixes

- Show C-p groups hint only when group field is focused in [#323](https://github.com/agent-of-empires/agent-of-empires/pull/323) by [@hansonkim](https://github.com/hansonkim) ([`c2ce2a5`](https://github.com/agent-of-empires/agent-of-empires/commit/c2ce2a51f9c119dcd53ad6848f23cdf376842514))
- Stopped status would never return from that state in [#324](https://github.com/agent-of-empires/agent-of-empires/pull/324) by [@njbrake](https://github.com/njbrake) ([`870807a`](https://github.com/agent-of-empires/agent-of-empires/commit/870807a5769014a848ec4b6765b8900c2bdb1bfd))
- Output pane freeze in [#325](https://github.com/agent-of-empires/agent-of-empires/pull/325) by [@njbrake](https://github.com/njbrake) ([`c941064`](https://github.com/agent-of-empires/agent-of-empires/commit/c941064937e92356c86f0d4ff4d8554250351b12))
- Validate project path exists before creating session in [#327](https://github.com/agent-of-empires/agent-of-empires/pull/327) by [@hansonkim](https://github.com/hansonkim) ([`6d72398`](https://github.com/agent-of-empires/agent-of-empires/commit/6d723980439a0677e5a4a7407b1ea4c664e86e98))
- Seed .sandbox-gitconfig so git works in Claude Code sandboxes in [#336](https://github.com/agent-of-empires/agent-of-empires/pull/336) by [@njbrake](https://github.com/njbrake) ([`a285481`](https://github.com/agent-of-empires/agent-of-empires/commit/a28548163088b27147fd830244b5c7c04e7ba683))
- E2e harness use dedicated tmux socket in [#344](https://github.com/agent-of-empires/agent-of-empires/pull/344) by [@Roberto-XY](https://github.com/Roberto-XY) ([`b0975e8`](https://github.com/agent-of-empires/agent-of-empires/commit/b0975e8462e0ffb14bba95b6c84aa5825274b45a))


### Features

- Add path autocomplete in new session pane in [#329](https://github.com/agent-of-empires/agent-of-empires/pull/329) by [@njbrake](https://github.com/njbrake) ([`6c0bc76`](https://github.com/agent-of-empires/agent-of-empires/commit/6c0bc76adbf6b01dceec1f75c8a5c75b930d770f))
- Add profile rename command in [#334](https://github.com/agent-of-empires/agent-of-empires/pull/334) by [@njbrake](https://github.com/njbrake) ([`aa03032`](https://github.com/agent-of-empires/agent-of-empires/commit/aa03032bae0a16d3269f1f251ba07dab27bfceee))
- Add Dracula theme in [#338](https://github.com/agent-of-empires/agent-of-empires/pull/338) by [@jerome-benoit](https://github.com/jerome-benoit) ([`de858fc`](https://github.com/agent-of-empires/agent-of-empires/commit/de858fc0e7027f1cc965763dbbfd7297ef537162))
- Add e2e test framework with recording support in [#341](https://github.com/agent-of-empires/agent-of-empires/pull/341) by [@njbrake](https://github.com/njbrake) ([`be43dbb`](https://github.com/agent-of-empires/agent-of-empires/commit/be43dbb69cf107f2e98cfae5677ca092684b7792))
- Post e2e recording GIFs inline on PR comments in [#342](https://github.com/agent-of-empires/agent-of-empires/pull/342) by [@njbrake](https://github.com/njbrake) ([`21a55fa`](https://github.com/agent-of-empires/agent-of-empires/commit/21a55fa378fc9615069c5a7c7b2db3600ccdb1d8))
- Add port mapping support for sandbox containers in [#349](https://github.com/agent-of-empires/agent-of-empires/pull/349) by [@pds](https://github.com/pds) ([`e27f1f4`](https://github.com/agent-of-empires/agent-of-empires/commit/e27f1f44c803abca911b9cbff434645eea5a2625))


### Other

- Duplicate mount points bug by [@njbrake](https://github.com/njbrake) ([`92d2e53`](https://github.com/agent-of-empires/agent-of-empires/commit/92d2e5304dad355114519f22a816de3e68aa37e8))



### New Contributors

- [@pds](https://github.com/pds) made their first contribution in [#349](https://github.com/agent-of-empires/agent-of-empires/pull/349)
- [@Roberto-XY](https://github.com/Roberto-XY) made their first contribution in [#344](https://github.com/agent-of-empires/agent-of-empires/pull/344)
- [@hansonkim](https://github.com/hansonkim) made their first contribution in [#327](https://github.com/agent-of-empires/agent-of-empires/pull/327)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.13.0...v0.13.1
## [0.13.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.13.0) - 2026-02-24



### Bug Fixes

- **nix:** Remove deprecated darwin SDK deps and add flake eval to CI in [#316](https://github.com/agent-of-empires/agent-of-empires/pull/316) by [@jerome-benoit](https://github.com/jerome-benoit) ([`3db658f`](https://github.com/agent-of-empires/agent-of-empires/commit/3db658f6c46a56b4014cdc7bc2c09e8c3459bba5))
- Macos keychain overwriting refreshed token in [#318](https://github.com/agent-of-empires/agent-of-empires/pull/318) by [@njbrake](https://github.com/njbrake) ([`767f724`](https://github.com/agent-of-empires/agent-of-empires/commit/767f72474f5b290b9240706e44584871def472a0))
- Cursor jump on search in [#320](https://github.com/agent-of-empires/agent-of-empires/pull/320) by [@njbrake](https://github.com/njbrake) ([`7b064e2`](https://github.com/agent-of-empires/agent-of-empires/commit/7b064e2462fc70f7612831d7522e24617cdc0365))


### Features

- Better search for quick session access in [#319](https://github.com/agent-of-empires/agent-of-empires/pull/319) by [@njbrake](https://github.com/njbrake) ([`ecd8c9c`](https://github.com/agent-of-empires/agent-of-empires/commit/ecd8c9c9e6e3965e3741bd75e72bdbf95e579bf6))
- Add Cursor CLI (agent) support in [#285](https://github.com/agent-of-empires/agent-of-empires/pull/285) by [@covlllp](https://github.com/covlllp) ([`85e9075`](https://github.com/agent-of-empires/agent-of-empires/commit/85e907558169165abf8ec2ef243082903d2d69a3))


### Other

- Enter clears search by [@njbrake](https://github.com/njbrake) ([`cb0bc04`](https://github.com/agent-of-empires/agent-of-empires/commit/cb0bc04db68d0e84de54882301e9364f4d4eadf1))



### New Contributors

- [@covlllp](https://github.com/covlllp) made their first contribution in [#285](https://github.com/agent-of-empires/agent-of-empires/pull/285)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.12.5...v0.13.0
## [0.12.5](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.12.5) - 2026-02-23



### Bug Fixes

- **website:** Broken brew link in [#307](https://github.com/agent-of-empires/agent-of-empires/pull/307) by [@njbrake](https://github.com/njbrake) ([`81e78f2`](https://github.com/agent-of-empires/agent-of-empires/commit/81e78f2aadfa8bf544dcc4e6af29511354f6e98b))
- Dirpicker scroll offscreen and unintuitive UX(#313) in [#313](https://github.com/agent-of-empires/agent-of-empires/pull/313) by [@njbrake](https://github.com/njbrake) ([`909f61d`](https://github.com/agent-of-empires/agent-of-empires/commit/909f61d411a8a1b5ce30550ddbdda16cbf9860c7))


### Features

- **tui:** Add theme system with 3 built-in themes in [#299](https://github.com/agent-of-empires/agent-of-empires/pull/299) by [@jerome-benoit](https://github.com/jerome-benoit) ([`684397e`](https://github.com/agent-of-empires/agent-of-empires/commit/684397ea3f2a12c5202da6a2f52f600d2f480685))
- Ability to stop container in [#310](https://github.com/agent-of-empires/agent-of-empires/pull/310) by [@njbrake](https://github.com/njbrake) ([`25aaf86`](https://github.com/agent-of-empires/agent-of-empires/commit/25aaf861d6242ff4f64077ef385308ad1b070025))
- **nix:** Add shell completions and enriched meta to flake in [#314](https://github.com/agent-of-empires/agent-of-empires/pull/314) by [@jerome-benoit](https://github.com/jerome-benoit) ([`f3613b6`](https://github.com/agent-of-empires/agent-of-empires/commit/f3613b69e620315c0351a7a8ce61e37a666e3b2a))


### Other

- Worktrees dos by [@njbrake](https://github.com/njbrake) ([`7103d7d`](https://github.com/agent-of-empires/agent-of-empires/commit/7103d7dd481471cf94d6f4919845916b5d5abbc4))
- Agents by [@njbrake](https://github.com/njbrake) ([`dd9bbad`](https://github.com/agent-of-empires/agent-of-empires/commit/dd9bbad090e8b0f8809d3413c2a932ec0f5d9b2a))
- Add Nix flake for building the project in [#309](https://github.com/agent-of-empires/agent-of-empires/pull/309) by [@neunenak](https://github.com/neunenak) ([`57c9d84`](https://github.com/agent-of-empires/agent-of-empires/commit/57c9d84027e84f5122472985ff1ec9ffcceb36cd))



### New Contributors

- [@neunenak](https://github.com/neunenak) made their first contribution in [#309](https://github.com/agent-of-empires/agent-of-empires/pull/309)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.12.4...v0.12.5
## [0.12.4](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.12.4) - 2026-02-19



### Bug Fixes

- Docs view on mobile in [#283](https://github.com/agent-of-empires/agent-of-empires/pull/283) by [@njbrake](https://github.com/njbrake) ([`5db302d`](https://github.com/agent-of-empires/agent-of-empires/commit/5db302ded98c7605262d0f1f9324db40e1444d64))
- Dependabot action(#286) in [#286](https://github.com/agent-of-empires/agent-of-empires/pull/286) by [@njbrake](https://github.com/njbrake) ([`bfe3702`](https://github.com/agent-of-empires/agent-of-empires/commit/bfe3702207edfe3314356f948cc0e4bff652d0f0))


### Features

- Force delete option for git worktrees in [#304](https://github.com/agent-of-empires/agent-of-empires/pull/304) by [@njbrake](https://github.com/njbrake) ([`abe7d82`](https://github.com/agent-of-empires/agent-of-empires/commit/abe7d82e2b89d29d82b3defa92847a8bdaedc10b))
- Allow yolo outside of aoe sandbox in [#305](https://github.com/agent-of-empires/agent-of-empires/pull/305) by [@njbrake](https://github.com/njbrake) ([`648ecb0`](https://github.com/agent-of-empires/agent-of-empires/commit/648ecb0f3674c864f7af194c542293d6558eb3e6))


### Other

- Brew in [#279](https://github.com/agent-of-empires/agent-of-empires/pull/279) by [@njbrake](https://github.com/njbrake) ([`4470fd4`](https://github.com/agent-of-empires/agent-of-empires/commit/4470fd45c54a24b05ba0c4827835fc339dfd6200))
- Update README.md by [@njbrake](https://github.com/njbrake) ([`240b25f`](https://github.com/agent-of-empires/agent-of-empires/commit/240b25f630819b3e67e67c2ecb914b194fa09026))
- Revert "chore(deps): bump @astrojs/sitemap from 3.1.6 to 3.7.0 in /website (#…" in [#294](https://github.com/agent-of-empires/agent-of-empires/pull/294) by [@njbrake](https://github.com/njbrake) ([`c53bafa`](https://github.com/agent-of-empires/agent-of-empires/commit/c53bafaff3efeecd41471daeb75dd2431a229baa))
- Fix worktree repo resolution in [#296](https://github.com/agent-of-empires/agent-of-empires/pull/296) by [@sbillig](https://github.com/sbillig) ([`8471f0e`](https://github.com/agent-of-empires/agent-of-empires/commit/8471f0e09e4f09771bea28a316369ac874916828))
- Pr temp check in [#301](https://github.com/agent-of-empires/agent-of-empires/pull/301) by [@njbrake](https://github.com/njbrake) ([`e98cf6d`](https://github.com/agent-of-empires/agent-of-empires/commit/e98cf6d75464911caaff13ffa2c72062300eba24))
- Dependabot fixing in [#302](https://github.com/agent-of-empires/agent-of-empires/pull/302) by [@njbrake](https://github.com/njbrake) ([`c2c42f1`](https://github.com/agent-of-empires/agent-of-empires/commit/c2c42f19830abfb6474beb82dc08b68654db6a67))



### New Contributors

- [@sbillig](https://github.com/sbillig) made their first contribution in [#296](https://github.com/agent-of-empires/agent-of-empires/pull/296)
- [@reneleonhardt](https://github.com/reneleonhardt) made their first contribution in [#281](https://github.com/agent-of-empires/agent-of-empires/pull/281)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.12.3...v0.12.4
## [0.12.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.12.3) - 2026-02-18



### Other

- Change token to use RELEASE_TOKEN for checkout by [@njbrake](https://github.com/njbrake) ([`ef4d854`](https://github.com/agent-of-empires/agent-of-empires/commit/ef4d85413c218092ffd3e6015cd6495abe79faa1))
- Update release.yml to include HOMEBREW_NO_INSTALL_FROM_API by [@njbrake](https://github.com/njbrake) ([`d95a6c4`](https://github.com/agent-of-empires/agent-of-empires/commit/d95a6c4f9ef1a2c8593cdc7283e9ef44bb08b239))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.12.2...v0.12.3
## [0.12.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.12.2) - 2026-02-18



### Other

- Release action workflow in [#276](https://github.com/agent-of-empires/agent-of-empires/pull/276) by [@njbrake](https://github.com/njbrake) ([`43953b3`](https://github.com/agent-of-empires/agent-of-empires/commit/43953b30cd0fcd8ba9a2b2eb1d1fda057610da80))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.12.1...v0.12.2
## [0.12.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.12.1) - 2026-02-17



### Bug Fixes

- Skip migrations for completion command in [#275](https://github.com/agent-of-empires/agent-of-empires/pull/275) by [@jerome-benoit](https://github.com/jerome-benoit) ([`681b0b1`](https://github.com/agent-of-empires/agent-of-empires/commit/681b0b1e7a698fd40d14e149da969435b80aff81))


### Features

- Add shell completion support in [#261](https://github.com/agent-of-empires/agent-of-empires/pull/261) by [@jerome-benoit](https://github.com/jerome-benoit) ([`1e548cf`](https://github.com/agent-of-empires/agent-of-empires/commit/1e548cf55d72e7b043553c4a9733cadd71253f26))


### Other

- Review pr skill update ([`3d9c6cf`](https://github.com/agent-of-empires/agent-of-empires/commit/3d9c6cfe8b7f7cf5ce2bc0780a8ead102c8e5498))
- Version ([`79dc8f4`](https://github.com/agent-of-empires/agent-of-empires/commit/79dc8f44a24049eb389e7c052a8b4900ebd515b6))



### New Contributors

- [@jerome-benoit](https://github.com/jerome-benoit) made their first contribution in [#275](https://github.com/agent-of-empires/agent-of-empires/pull/275)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.12.0...v0.12.1
## [0.12.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.12.0) - 2026-02-17



### Bug Fixes

- Contribution page render in [#240](https://github.com/agent-of-empires/agent-of-empires/pull/240) by [@njbrake](https://github.com/njbrake) ([`a646f64`](https://github.com/agent-of-empires/agent-of-empires/commit/a646f64579a9a9963c18354c1cac8f0a79e1c415))
- Multiline custom sandbox instructions break sandbox launch in [#263](https://github.com/agent-of-empires/agent-of-empires/pull/263) by [@njbrake](https://github.com/njbrake) ([`14ec0b4`](https://github.com/agent-of-empires/agent-of-empires/commit/14ec0b4239cf29631e0093f0d5db5375b916a5c5))
- Handle dead tmux sessions in [#264](https://github.com/agent-of-empires/agent-of-empires/pull/264) by [@njbrake](https://github.com/njbrake) ([`59be3d7`](https://github.com/agent-of-empires/agent-of-empires/commit/59be3d7aed6bd3ed5afea14a7a58f6a584036054))
- Remove unnamed (anon) volumes in [#271](https://github.com/agent-of-empires/agent-of-empires/pull/271) by [@njbrake](https://github.com/njbrake) ([`ecb5e3b`](https://github.com/agent-of-empires/agent-of-empires/commit/ecb5e3b861b6ff4f5d4628894a89cee3ad926451))


### Features

- Add `session rename` CLI command in [#242](https://github.com/agent-of-empires/agent-of-empires/pull/242) by [@lazyoft](https://github.com/lazyoft) ([`18120f1`](https://github.com/agent-of-empires/agent-of-empires/commit/18120f13a568033f7b8ce97e04cb9b276ee83735))
- Custom Instructions for sandbox Claude/Codex Agents in [#244](https://github.com/agent-of-empires/agent-of-empires/pull/244) by [@njbrake](https://github.com/njbrake) ([`7c307cc`](https://github.com/agent-of-empires/agent-of-empires/commit/7c307cc93758379e1303191721a018fe5115b41c))
- Better custom sandbox instructions edit in [#258](https://github.com/agent-of-empires/agent-of-empires/pull/258) by [@njbrake](https://github.com/njbrake) ([`c2cc324`](https://github.com/agent-of-empires/agent-of-empires/commit/c2cc324ab86a520229d55e1fce4e7d66ed34c0ee))
- Initial support for Apple containers in [#248](https://github.com/agent-of-empires/agent-of-empires/pull/248) by [@njbrake](https://github.com/njbrake) ([`f6841b3`](https://github.com/agent-of-empires/agent-of-empires/commit/f6841b3b24d3e26f93773611fc66041e84824de4))
- Use shared sandbox directories for agent auth instead of docker volumes(#246) in [#246](https://github.com/agent-of-empires/agent-of-empires/pull/246) by [@peteski22](https://github.com/peteski22) ([`457b6c6`](https://github.com/agent-of-empires/agent-of-empires/commit/457b6c6a038000af64420d3bbdf79248b8e67f24))


### Other

- Dir pick in [#243](https://github.com/agent-of-empires/agent-of-empires/pull/243) by [@njbrake](https://github.com/njbrake) ([`adc89f4`](https://github.com/agent-of-empires/agent-of-empires/commit/adc89f41add58e217ebbccd0be8d1262f1e78d36))
- Add Star History section to README by [@njbrake](https://github.com/njbrake) ([`bb3c508`](https://github.com/agent-of-empires/agent-of-empires/commit/bb3c50886b6fc9106e6f0726095d55efd011d864))
- Jq in [#249](https://github.com/agent-of-empires/agent-of-empires/pull/249) by [@njbrake](https://github.com/njbrake) ([`9b2ca69`](https://github.com/agent-of-empires/agent-of-empires/commit/9b2ca699d6564470ed8789273a52be2c58140e4a))
- Add checkbox for AI agent in PR template by [@njbrake](https://github.com/njbrake) ([`3f4e7de`](https://github.com/agent-of-empires/agent-of-empires/commit/3f4e7debdcf4350643e3ccd5a007e77e7ae867e2))
- Version bump ([`ebad8e3`](https://github.com/agent-of-empires/agent-of-empires/commit/ebad8e331383e0ba6f699432120c916e6ee4aca6))



### New Contributors

- [@](https://github.com/) made their first contribution in [#](https://github.com/agent-of-empires/agent-of-empires/pull/)
- [@peteski22](https://github.com/peteski22) made their first contribution in [#246](https://github.com/agent-of-empires/agent-of-empires/pull/246)
- [@dependabot[bot]](https://github.com/dependabot[bot]) made their first contribution in [#255](https://github.com/agent-of-empires/agent-of-empires/pull/255)
- [@lazyoft](https://github.com/lazyoft) made their first contribution in [#242](https://github.com/agent-of-empires/agent-of-empires/pull/242)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.11.2...v0.12.0
## [0.11.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.11.2) - 2026-02-09



### Bug Fixes

- **sandbox:** Apply extra_volumes config when creating containers in [#237](https://github.com/agent-of-empires/agent-of-empires/pull/237) by [@nirok80](https://github.com/nirok80) ([`3a4b112`](https://github.com/agent-of-empires/agent-of-empires/commit/3a4b112629ed1185ff59072c94868eac643c888c))
- Action PR format in [#239](https://github.com/agent-of-empires/agent-of-empires/pull/239) by [@njbrake](https://github.com/njbrake) ([`65ddfd4`](https://github.com/agent-of-empires/agent-of-empires/commit/65ddfd45e2dbfed8a3f04a22f4b2db166e4cdbb4))


### Other

- Bump version to 0.11.2 by [@njbrake](https://github.com/njbrake) ([`0fa377c`](https://github.com/agent-of-empires/agent-of-empires/commit/0fa377c874dab673eb43541c94357aab24d68303))



### New Contributors

- [@nirok80](https://github.com/nirok80) made their first contribution in [#237](https://github.com/agent-of-empires/agent-of-empires/pull/237)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.11.1...v0.11.2
## [0.11.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.11.1) - 2026-02-03



### Bug Fixes

- Don't hang when offline in [#219](https://github.com/agent-of-empires/agent-of-empires/pull/219) by [@njbrake](https://github.com/njbrake) ([`066d6ae`](https://github.com/agent-of-empires/agent-of-empires/commit/066d6aeb97cf02c0bba07b54093ca5f1831aeb38))


### Features

- Filter and select group and branch in new session popup in [#220](https://github.com/agent-of-empires/agent-of-empires/pull/220) by [@njbrake](https://github.com/njbrake) ([`5c6f4e5`](https://github.com/agent-of-empires/agent-of-empires/commit/5c6f4e50d7620c4edfc3e55f3be5da64713dad62))
- Unifying docs style with splash page in [#221](https://github.com/agent-of-empires/agent-of-empires/pull/221) by [@njbrake](https://github.com/njbrake) ([`483f7c3`](https://github.com/agent-of-empires/agent-of-empires/commit/483f7c3649618f00a97888e4d758ab1d675c8129))
- Display ver in TUI in [#224](https://github.com/agent-of-empires/agent-of-empires/pull/224) by [@njbrake](https://github.com/njbrake) ([`aa79d86`](https://github.com/agent-of-empires/agent-of-empires/commit/aa79d86ae99cca5499ac9b95fbbf4788aaa4a5bf))
- Add dynamic contributor count badge to README in [#225](https://github.com/agent-of-empires/agent-of-empires/pull/225) by [@njbrake](https://github.com/njbrake) ([`60ae32b`](https://github.com/agent-of-empires/agent-of-empires/commit/60ae32b30cbe95a9a61cda73814eb1a5352e42bf))
- Docker configure men cpu limits in [#226](https://github.com/agent-of-empires/agent-of-empires/pull/226) by [@njbrake](https://github.com/njbrake) ([`4386a96`](https://github.com/agent-of-empires/agent-of-empires/commit/4386a9633ae6105f961729ac016f87bf364df8ec))
- Optional ssh mount in [#227](https://github.com/agent-of-empires/agent-of-empires/pull/227) by [@njbrake](https://github.com/njbrake) ([`c84c03e`](https://github.com/agent-of-empires/agent-of-empires/commit/c84c03e743f4d4a2dacf5397e535b8223ac54c80))
- Editable hooks and repo level settings tab in [#231](https://github.com/agent-of-empires/agent-of-empires/pull/231) by [@njbrake](https://github.com/njbrake) ([`647cbc6`](https://github.com/agent-of-empires/agent-of-empires/commit/647cbc6fb69c2c186f4bdb418031ca6ec9fce381))
- Better file picker in [#232](https://github.com/agent-of-empires/agent-of-empires/pull/232) by [@njbrake](https://github.com/njbrake) ([`d981457`](https://github.com/agent-of-empires/agent-of-empires/commit/d9814573366fc9314714d1d7d5e951153b0aef91))


### Other

- Update SUMMARY.md by [@njbrake](https://github.com/njbrake) ([`d9324fb`](https://github.com/agent-of-empires/agent-of-empires/commit/d9324fb06f371f544407bf9931d39ee6360b808f))
- Update sounds.md by [@njbrake](https://github.com/njbrake) ([`5211e63`](https://github.com/agent-of-empires/agent-of-empires/commit/5211e63f825dcf8a7f36e3066fee01c52dd75362))
- Leaderboard in [#212](https://github.com/agent-of-empires/agent-of-empires/pull/212) by [@njbrake](https://github.com/njbrake) ([`d55f369`](https://github.com/agent-of-empires/agent-of-empires/commit/d55f369a0a5f6ab9386e56c0c7e3ea57fbb39ff0))
- Credit in [#214](https://github.com/agent-of-empires/agent-of-empires/pull/214) by [@njbrake](https://github.com/njbrake) ([`8efcbe1`](https://github.com/agent-of-empires/agent-of-empires/commit/8efcbe1891030475ef345e062879b0178921a9dc))
- Update credits.yml by [@njbrake](https://github.com/njbrake) ([`7f91f2c`](https://github.com/agent-of-empires/agent-of-empires/commit/7f91f2cd86c178a29d9c3fc3b9a8e5ed4db32ab1))
- Credit in [#217](https://github.com/agent-of-empires/agent-of-empires/pull/217) by [@njbrake](https://github.com/njbrake) ([`98f758a`](https://github.com/agent-of-empires/agent-of-empires/commit/98f758a261e4617f17dc9a1617be01826180e993))
- Merge in [#218](https://github.com/agent-of-empires/agent-of-empires/pull/218) by [@njbrake](https://github.com/njbrake) ([`820f827`](https://github.com/agent-of-empires/agent-of-empires/commit/820f82744328e7fce35e78d0f4e4fe537875b56a))
- Yt in [#228](https://github.com/agent-of-empires/agent-of-empires/pull/228) by [@njbrake](https://github.com/njbrake) ([`54980db`](https://github.com/agent-of-empires/agent-of-empires/commit/54980db0a0de5209c02c03669fd0b77413b9bf4c))
- Bump version from 0.11.0 to 0.11.1 by [@njbrake](https://github.com/njbrake) ([`06294d6`](https://github.com/agent-of-empires/agent-of-empires/commit/06294d628a7ce063fb8e7de7a6ab8a6273147bbe))



### New Contributors

- [@github-actions[bot]](https://github.com/github-actions[bot]) made their first contribution in [#](https://github.com/agent-of-empires/agent-of-empires/pull/)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.11.0...v0.11.1
## [0.11.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.11.0) - 2026-02-02



### Bug Fixes

- Diff shows merge view like github in [#207](https://github.com/agent-of-empires/agent-of-empires/pull/207) by [@njbrake](https://github.com/njbrake) ([`d77d19b`](https://github.com/agent-of-empires/agent-of-empires/commit/d77d19bf68ba5d402c6751dd5f7e2bec9ddcdfaa))


### Features

- Optional sounds! in [#211](https://github.com/agent-of-empires/agent-of-empires/pull/211) by [@njbrake](https://github.com/njbrake) ([`c297272`](https://github.com/agent-of-empires/agent-of-empires/commit/c297272780abcbd9a273ddf8d6ce7709bee88c44))


### Other

- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`cb30c99`](https://github.com/agent-of-empires/agent-of-empires/commit/cb30c99265e1535f7ce52877ee290afcf2bc1b1e))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.10.1...v0.11.0
## [0.10.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.10.1) - 2026-02-01



### Bug Fixes

- Profile should override global in [#190](https://github.com/agent-of-empires/agent-of-empires/pull/190) by [@njbrake](https://github.com/njbrake) ([`dafe02c`](https://github.com/agent-of-empires/agent-of-empires/commit/dafe02c8eca41d13cc712de754c86273ca5e7c77))
- Race condition for tmux resizing on sandbox creation in [#201](https://github.com/agent-of-empires/agent-of-empires/pull/201) by [@njbrake](https://github.com/njbrake) ([`16739fb`](https://github.com/agent-of-empires/agent-of-empires/commit/16739fbdf8d3fa7711e80b15b1ff6dd8e81dfd61))


### Features

- Configureable dir ignores between sandbox and host in [#188](https://github.com/agent-of-empires/agent-of-empires/pull/188) by [@njbrake](https://github.com/njbrake) ([`ade917c`](https://github.com/agent-of-empires/agent-of-empires/commit/ade917cb917a706a7d9a4c4379a8dcdb9ad855fe))
- Pass key=val env vars through in [#191](https://github.com/agent-of-empires/agent-of-empires/pull/191) by [@njbrake](https://github.com/njbrake) ([`f21bf25`](https://github.com/agent-of-empires/agent-of-empires/commit/f21bf25dfd67a5de12e0efc73855d1c867d67218))
- `.aoe` per-repo config in [#200](https://github.com/agent-of-empires/agent-of-empires/pull/200) by [@njbrake](https://github.com/njbrake) ([`6843f2a`](https://github.com/agent-of-empires/agent-of-empires/commit/6843f2ac9413cdbe6022998eedd3732493b9af9d))


### Other

- Resize diff view columns in [#187](https://github.com/agent-of-empires/agent-of-empires/pull/187) by [@njbrake](https://github.com/njbrake) ([`2a27d06`](https://github.com/agent-of-empires/agent-of-empires/commit/2a27d0665ba8619729ddac0da1837f22f69e19af))
- Resizeable in [#195](https://github.com/agent-of-empires/agent-of-empires/pull/195) by [@njbrake](https://github.com/njbrake) ([`eda3243`](https://github.com/agent-of-empires/agent-of-empires/commit/eda32431a65c44345dd7d3dbec0d2095175ccaf4))
- Website pages for usage guides in [#196](https://github.com/agent-of-empires/agent-of-empires/pull/196) by [@njbrake](https://github.com/njbrake) ([`d1076bd`](https://github.com/agent-of-empires/agent-of-empires/commit/d1076bdefbee45364d5ac9383f53af6071b77570))
- Prune stale worktrees and log errors in [#197](https://github.com/agent-of-empires/agent-of-empires/pull/197) by [@njbrake](https://github.com/njbrake) ([`03d469e`](https://github.com/agent-of-empires/agent-of-empires/commit/03d469e0485a5968949f5c787ce3e2a9bd3a3ec4))
- If branch isn't local, look for remote in [#198](https://github.com/agent-of-empires/agent-of-empires/pull/198) by [@njbrake](https://github.com/njbrake) ([`1db0d3d`](https://github.com/agent-of-empires/agent-of-empires/commit/1db0d3ddb11d521adfa68742a131ddbbe02317b9))
- Remember resize in [#199](https://github.com/agent-of-empires/agent-of-empires/pull/199) by [@njbrake](https://github.com/njbrake) ([`7047d43`](https://github.com/agent-of-empires/agent-of-empires/commit/7047d43cc8efba1f90474e93db9ff473e100e4db))
- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`cb56362`](https://github.com/agent-of-empires/agent-of-empires/commit/cb563622ec07d9f7d69d1eb236b0b9887738de57))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.10.0...v0.10.1
## [0.10.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.10.0) - 2026-01-29



### Features

- Move website to astro in [#183](https://github.com/agent-of-empires/agent-of-empires/pull/183) by [@njbrake](https://github.com/njbrake) ([`dd64998`](https://github.com/agent-of-empires/agent-of-empires/commit/dd649988a09a5a2ea50f5b4a05aefb7df4cb444f))
- View and edit the diff in the TUI! in [#186](https://github.com/agent-of-empires/agent-of-empires/pull/186) by [@njbrake](https://github.com/njbrake) ([`53c8ec3`](https://github.com/agent-of-empires/agent-of-empires/commit/53c8ec31fdfbad81aefc50741f9349bb7b42b2a4))


### Other

- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`5ed849f`](https://github.com/agent-of-empires/agent-of-empires/commit/5ed849f25ab946c42e7e9ee9e727ecff516d6a10))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.9.0...v0.10.0
## [0.9.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.9.0) - 2026-01-28



### Features

- Map in the whole git repo, set work dir to worktree in [#181](https://github.com/agent-of-empires/agent-of-empires/pull/181) by [@njbrake](https://github.com/njbrake) ([`82b4468`](https://github.com/agent-of-empires/agent-of-empires/commit/82b4468cde4fe6c052fc5bb6007b145462e31aeb))
- Support Gemini CLI in [#182](https://github.com/agent-of-empires/agent-of-empires/pull/182) by [@njbrake](https://github.com/njbrake) ([`05479e3`](https://github.com/agent-of-empires/agent-of-empires/commit/05479e3eb0bc67417f5a12342d0f00b98d4f5458))


### Other

- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`1b4f59f`](https://github.com/agent-of-empires/agent-of-empires/commit/1b4f59f2b2011be4546989b61ef1ab74dfae7a8a))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.8.3...v0.9.0
## [0.8.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.8.3) - 2026-01-28



### Bug Fixes

- Sitemap url in [#173](https://github.com/agent-of-empires/agent-of-empires/pull/173) by [@njbrake](https://github.com/njbrake) ([`10acab4`](https://github.com/agent-of-empires/agent-of-empires/commit/10acab43d3e1323dc2f4239c0f010d540e9f7b23))
- Correctly detect bare repos when running from worktree directory in [#174](https://github.com/agent-of-empires/agent-of-empires/pull/174) by [@njbrake](https://github.com/njbrake) ([`87fc666`](https://github.com/agent-of-empires/agent-of-empires/commit/87fc6663ae3b02aaa2d6ed193acd5e996c0f1e8e))
- Site build script in [#176](https://github.com/agent-of-empires/agent-of-empires/pull/176) by [@njbrake](https://github.com/njbrake) ([`9adc15e`](https://github.com/agent-of-empires/agent-of-empires/commit/9adc15eee38a5e748a8f3995a952e7c89b5b21ce))


### Features

- Ability to move session to different profile in [#177](https://github.com/agent-of-empires/agent-of-empires/pull/177) by [@njbrake](https://github.com/njbrake) ([`daed053`](https://github.com/agent-of-empires/agent-of-empires/commit/daed0539def7d2b04080192d95b75fe12d0d0c87))
- Ability to add extra env vars to single container in [#178](https://github.com/agent-of-empires/agent-of-empires/pull/178) by [@njbrake](https://github.com/njbrake) ([`fd6a685`](https://github.com/agent-of-empires/agent-of-empires/commit/fd6a685b082398fda765d48a28cabf354c41dfa1))
- Terminal can connect to either host or sandbox in [#180](https://github.com/agent-of-empires/agent-of-empires/pull/180) by [@njbrake](https://github.com/njbrake) ([`048a775`](https://github.com/agent-of-empires/agent-of-empires/commit/048a775d0c6356510936a3165538ea6a53483a2d))


### Other

- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`bff6731`](https://github.com/agent-of-empires/agent-of-empires/commit/bff67315d9814cd2a0def0468ccb02392701f2be))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.8.2...v0.8.3
## [0.8.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.8.2) - 2026-01-27



### Features

- Option to delete branch when deleting worktree in [#170](https://github.com/agent-of-empires/agent-of-empires/pull/170) by [@njbrake](https://github.com/njbrake) ([`9a0a76a`](https://github.com/agent-of-empires/agent-of-empires/commit/9a0a76ac53e6d25a5c207f83c029ec94e59c8af6))


### Other

- Mistral sandbox by [@njbrake](https://github.com/njbrake) ([`fc827d5`](https://github.com/agent-of-empires/agent-of-empires/commit/fc827d54ddc4f25fd1b7f85367ab7895e9c26fb5))
- Merge branch 'main' of github.com:njbrake/agent-of-empires by [@njbrake](https://github.com/njbrake) ([`9d3986f`](https://github.com/agent-of-empires/agent-of-empires/commit/9d3986f4e8381703f37dc0211007a19636576428))
- Patches for mistral sandboxing and new gif by [@njbrake](https://github.com/njbrake) ([`e16a94e`](https://github.com/agent-of-empires/agent-of-empires/commit/e16a94e8fe89e54cd0d35a05d205a4595469b207))
- Website links by [@njbrake](https://github.com/njbrake) ([`e3c6ee4`](https://github.com/agent-of-empires/agent-of-empires/commit/e3c6ee422ccd16d9b57931db43eb7959451d9c02))
- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`4920859`](https://github.com/agent-of-empires/agent-of-empires/commit/4920859249648dbd58483c946a67cc988e541a0d))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.8.1...v0.8.2
## [0.8.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.8.1) - 2026-01-27



### Other

- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`ade5d53`](https://github.com/agent-of-empires/agent-of-empires/commit/ade5d531a18f7606bb7d2f06cd911e4e0760ed8f))
- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`c8625d1`](https://github.com/agent-of-empires/agent-of-empires/commit/c8625d1c56697493d20b2e8f7c36b9c19e1347f3))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.8.0...v0.8.1
## [0.8.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.8.0) - 2026-01-27



### Bug Fixes

- Fix error wrappng and vol mount by [@njbrake](https://github.com/njbrake) ([`1641b24`](https://github.com/agent-of-empires/agent-of-empires/commit/1641b241a9cffb2ebc5e15d397dcf0cdea477b13))


### Features

- Splashpage for website in [#165](https://github.com/agent-of-empires/agent-of-empires/pull/165) by [@njbrake](https://github.com/njbrake) ([`bbeff5e`](https://github.com/agent-of-empires/agent-of-empires/commit/bbeff5ef1188ec60e8f5fe3aaadc7759f39827cb))
- Support mistral vibe in [#168](https://github.com/agent-of-empires/agent-of-empires/pull/168) by [@njbrake](https://github.com/njbrake) ([`b1f3c90`](https://github.com/agent-of-empires/agent-of-empires/commit/b1f3c90b57a8cf69d186eaedad74f69de910fe88))


### Other

- Update index.html by [@njbrake](https://github.com/njbrake) ([`f3eee6a`](https://github.com/agent-of-empires/agent-of-empires/commit/f3eee6a362c916f615b065518fb6c0cc07c1ce94))
- Website by [@njbrake](https://github.com/njbrake) ([`79bc812`](https://github.com/agent-of-empires/agent-of-empires/commit/79bc812cfb30144f7f205c16de41f62c029ec430))
- Scripts by [@njbrake](https://github.com/njbrake) ([`5bec588`](https://github.com/agent-of-empires/agent-of-empires/commit/5bec58870575eff4dfdbf3dfaa84682c8e94bb6d))
- Cleanup by [@njbrake](https://github.com/njbrake) ([`eda9bca`](https://github.com/agent-of-empires/agent-of-empires/commit/eda9bca35972256ff1beecaf989e87780c0cc411))
- Chmod by [@njbrake](https://github.com/njbrake) ([`ae25fb7`](https://github.com/agent-of-empires/agent-of-empires/commit/ae25fb721ae32dfc3f1006b3e9ff6e895130976b))
- Update installation.md by [@njbrake](https://github.com/njbrake) ([`272cd99`](https://github.com/agent-of-empires/agent-of-empires/commit/272cd99c2d24f6a8746326fe663586ba5ebdc30e))
- Update index.html by [@njbrake](https://github.com/njbrake) ([`4e2fe49`](https://github.com/agent-of-empires/agent-of-empires/commit/4e2fe4976106ebcf740483b4e22a5a98a9bfc7a7))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.7.0...v0.8.0
## [0.7.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.7.0) - 2026-01-26



### Bug Fixes

- **docker:** Git lfs in sandbox in [#162](https://github.com/agent-of-empires/agent-of-empires/pull/162) by [@njbrake](https://github.com/njbrake) ([`f2f2f80`](https://github.com/agent-of-empires/agent-of-empires/commit/f2f2f808730dbebd0d21295df1042e2b83a5b5e8))


### Features

- **tui:** Ability to rename group in [#163](https://github.com/agent-of-empires/agent-of-empires/pull/163) by [@njbrake](https://github.com/njbrake) ([`234cb62`](https://github.com/agent-of-empires/agent-of-empires/commit/234cb62498aa779282a3d85b5a0384a4b427cddd))
- Mouse mode as an option in [#164](https://github.com/agent-of-empires/agent-of-empires/pull/164) by [@njbrake](https://github.com/njbrake) ([`5646863`](https://github.com/agent-of-empires/agent-of-empires/commit/5646863dddc2629556af511e985322d7c50966ab))


### Other

- Ai statement in [#153](https://github.com/agent-of-empires/agent-of-empires/pull/153) by [@njbrake](https://github.com/njbrake) ([`47ee69d`](https://github.com/agent-of-empires/agent-of-empires/commit/47ee69d19defe5b318d875a30cd6138fa4bf70b1))
- Update config.yml by [@njbrake](https://github.com/njbrake) ([`eb43e91`](https://github.com/agent-of-empires/agent-of-empires/commit/eb43e9182c25b030eab8e51deab06e7f9840e262))
- Remove emdashes in [#158](https://github.com/agent-of-empires/agent-of-empires/pull/158) by [@njbrake](https://github.com/njbrake) ([`f126bd3`](https://github.com/agent-of-empires/agent-of-empires/commit/f126bd3706e2be55a8385e9614f099825e186cd5))
- Update README.md by [@njbrake](https://github.com/njbrake) ([`685f2ba`](https://github.com/agent-of-empires/agent-of-empires/commit/685f2ba100c98350f4a768b4bdabd294c254d5af))
- Experimental settings page in TUI in [#155](https://github.com/agent-of-empires/agent-of-empires/pull/155) by [@njbrake](https://github.com/njbrake) ([`484fbe9`](https://github.com/agent-of-empires/agent-of-empires/commit/484fbe9b6b98b538a51e029b63f92906bea707d4))
- Update AGENTS.md by [@njbrake](https://github.com/njbrake) ([`3252c8e`](https://github.com/agent-of-empires/agent-of-empires/commit/3252c8e0993d55b021eb2259d96f2f47bfc4cd2f))
- Settings TUI cleanup in [#161](https://github.com/agent-of-empires/agent-of-empires/pull/161) by [@njbrake](https://github.com/njbrake) ([`3c611c8`](https://github.com/agent-of-empires/agent-of-empires/commit/3c611c8acbddefb71ec5266648546980d18cdf46))
- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`5e011e8`](https://github.com/agent-of-empires/agent-of-empires/commit/5e011e8d72707cd6db4ee593c88d67d5510fba1d))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.6.2...v0.7.0
## [0.6.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.6.2) - 2026-01-23



### Bug Fixes

- Suspending of agent with no way to recover in [#152](https://github.com/agent-of-empires/agent-of-empires/pull/152) by [@njbrake](https://github.com/njbrake) ([`86eadce`](https://github.com/agent-of-empires/agent-of-empires/commit/86eadcec67a93c6b25ad4ed5da9c922776e3350c))


### Other

- Not all processes killed when closing session in [#151](https://github.com/agent-of-empires/agent-of-empires/pull/151) by [@njbrake](https://github.com/njbrake) ([`e378b63`](https://github.com/agent-of-empires/agent-of-empires/commit/e378b63bcb4fe8fde6da6f9f205be43f44b3d6c1))
- Bump version to 0.6.2 by [@njbrake](https://github.com/njbrake) ([`cc4b257`](https://github.com/agent-of-empires/agent-of-empires/commit/cc4b257706c0c8cd7632d117b57fe4ff79946140))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.6.1...v0.6.2
## [0.6.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.6.1) - 2026-01-23



### Other

- Bump version from 0.5.7 to 0.6.1 by [@njbrake](https://github.com/njbrake) ([`b4233f8`](https://github.com/agent-of-empires/agent-of-empires/commit/b4233f8c251f4d739410b0222980748fe9c95c4f))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.6.0...v0.6.1
## [0.6.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.6.0) - 2026-01-23



### Bug Fixes

- Fix metrics reporting in [#137](https://github.com/agent-of-empires/agent-of-empires/pull/137) by [@njbrake](https://github.com/njbrake) ([`3e37f2c`](https://github.com/agent-of-empires/agent-of-empires/commit/3e37f2cd0b288d6ab3c0f4162cc39122a4a4c02b))


### Features

- Better message for image pull in [#146](https://github.com/agent-of-empires/agent-of-empires/pull/146) by [@njbrake](https://github.com/njbrake) ([`043dad9`](https://github.com/agent-of-empires/agent-of-empires/commit/043dad9c8f019075e0dcf5f427f9fcd3d0ad9af2))
- Trim whitespace for args when creating new session in [#148](https://github.com/agent-of-empires/agent-of-empires/pull/148) by [@njbrake](https://github.com/njbrake) ([`083787f`](https://github.com/agent-of-empires/agent-of-empires/commit/083787f54a2f544ec3650e466c09ac003335f2cc))
- Support git bare repos in [#147](https://github.com/agent-of-empires/agent-of-empires/pull/147) by [@njbrake](https://github.com/njbrake) ([`e1a3caa`](https://github.com/agent-of-empires/agent-of-empires/commit/e1a3caa837fe9a7c1c8df1968fab788d6dd570c4))


### Other

- Correct capitalization of 'AoE' in README by [@njbrake](https://github.com/njbrake) ([`73775ce`](https://github.com/agent-of-empires/agent-of-empires/commit/73775ce26aa9d4b47730046958a2f0f40fe539cd))
- Support codex in [#149](https://github.com/agent-of-empires/agent-of-empires/pull/149) by [@njbrake](https://github.com/njbrake) ([`741450c`](https://github.com/agent-of-empires/agent-of-empires/commit/741450c2a1559e6b5548cb5f1b651a6998f182a8))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.5.7...v0.6.0
## [0.5.7](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.5.7) - 2026-01-21



### Bug Fixes

- Custom sandbox images were ignored in [#136](https://github.com/agent-of-empires/agent-of-empires/pull/136) by [@njbrake](https://github.com/njbrake) ([`88578b5`](https://github.com/agent-of-empires/agent-of-empires/commit/88578b513def46edf60b0fa9b19c113de78019db))


### Other

- Cargo version check in [#133](https://github.com/agent-of-empires/agent-of-empires/pull/133) by [@njbrake](https://github.com/njbrake) ([`a99196a`](https://github.com/agent-of-empires/agent-of-empires/commit/a99196a35bfac0e80b67fea41a28f07786ca2690))
- Update guidelines for backwards compatibility and comments by [@njbrake](https://github.com/njbrake) ([`0eabbde`](https://github.com/agent-of-empires/agent-of-empires/commit/0eabbdedf985380d9a9be1b4f85673cb1ae1366b))
- Bump version from 0.5.6 to 0.5.7 by [@njbrake](https://github.com/njbrake) ([`e006e16`](https://github.com/agent-of-empires/agent-of-empires/commit/e006e161fed8c82c7ff34ddda28bf30c1b0de52f))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.5.6...v0.5.7
## [0.5.6](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.5.6) - 2026-01-21



### Bug Fixes

- **sandbox:** Tool PATH and allow local only image in [#128](https://github.com/agent-of-empires/agent-of-empires/pull/128) by [@njbrake](https://github.com/njbrake) ([`2a31842`](https://github.com/agent-of-empires/agent-of-empires/commit/2a31842e30db3150d446c7c1d771c742e3cfcea1))
- **tui:** Conditional rendering of attach tooltip hint in [#125](https://github.com/agent-of-empires/agent-of-empires/pull/125) by [@jlamberts](https://github.com/jlamberts) ([`459ee7c`](https://github.com/agent-of-empires/agent-of-empires/commit/459ee7c96d73086034ce17c360361d5bc24b0e36))
- Group deletion should not keep group container in [#129](https://github.com/agent-of-empires/agent-of-empires/pull/129) by [@njbrake](https://github.com/njbrake) ([`8bfcee2`](https://github.com/agent-of-empires/agent-of-empires/commit/8bfcee2e8be0e2211bbb985fc26ec0c989f90cfd))
- Re-expanding groups in [#132](https://github.com/agent-of-empires/agent-of-empires/pull/132) by [@njbrake](https://github.com/njbrake) ([`4ddd39a`](https://github.com/agent-of-empires/agent-of-empires/commit/4ddd39a99baa4eaff3e8065391447b354f48cc38))


### Other

- Update pull request template for clarity and AI usage by [@njbrake](https://github.com/njbrake) ([`fa5eca1`](https://github.com/agent-of-empires/agent-of-empires/commit/fa5eca12b621672f99c86c003f33a0db7ea14765))
- Bump version from 0.5.5 to 0.5.6 by [@njbrake](https://github.com/njbrake) ([`350e301`](https://github.com/agent-of-empires/agent-of-empires/commit/350e30100fa530ae69a1f2562c972edc2df8ca4e))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.5.5...v0.5.6
## [0.5.5](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.5.5) - 2026-01-20



### Bug Fixes

- Fix license file by [@njbrake](https://github.com/njbrake) ([`521e5c2`](https://github.com/agent-of-empires/agent-of-empires/commit/521e5c21ab3e9f7b401e36dbe965dbf98787690f))
- **tui:** Don't render delete option if no sessions in [#107](https://github.com/agent-of-empires/agent-of-empires/pull/107) by [@jlamberts](https://github.com/jlamberts) ([`0208171`](https://github.com/agent-of-empires/agent-of-empires/commit/0208171bee39b19d38dc337299ca71dddc402d2a))
- **sandbox:** Lazily patch volume mount permissions in [#113](https://github.com/agent-of-empires/agent-of-empires/pull/113) by [@njbrake](https://github.com/njbrake) ([`3ae0d4a`](https://github.com/agent-of-empires/agent-of-empires/commit/3ae0d4ab56423504b006120adb4cd0e5b13fc423))
- **sandbox:** Tmux window sizing race condition in [#114](https://github.com/agent-of-empires/agent-of-empires/pull/114) by [@njbrake](https://github.com/njbrake) ([`f03f560`](https://github.com/agent-of-empires/agent-of-empires/commit/f03f560bca6ee928211902990b098d548b05bb57))
- **tui:** Improve startup time in [#117](https://github.com/agent-of-empires/agent-of-empires/pull/117) by [@njbrake](https://github.com/njbrake) ([`e82cc44`](https://github.com/agent-of-empires/agent-of-empires/commit/e82cc444557bf6eb5b541f345c7486ad7ee48f1f))


### Features

- **tui:** Color running terminal status different from running agent in [#112](https://github.com/agent-of-empires/agent-of-empires/pull/112) by [@njbrake](https://github.com/njbrake) ([`f602155`](https://github.com/agent-of-empires/agent-of-empires/commit/f6021556709b7c5483a2b9230aeefd350ea19f60))
- **tui:** Use loading spinner page when launching sandbox in [#106](https://github.com/agent-of-empires/agent-of-empires/pull/106) by [@njbrake](https://github.com/njbrake) ([`beb87ce`](https://github.com/agent-of-empires/agent-of-empires/commit/beb87ce0b2c169d866f66975f718790c41d2d413))
- Add favicon and logo to documentation in [#119](https://github.com/agent-of-empires/agent-of-empires/pull/119) by [@njbrake](https://github.com/njbrake) ([`737bf19`](https://github.com/agent-of-empires/agent-of-empires/commit/737bf195bb2e33e74304ad31acf45fa95029b291))
- **tui:** Little tmux helper message at bottom of session toolbar in [#121](https://github.com/agent-of-empires/agent-of-empires/pull/121) by [@njbrake](https://github.com/njbrake) ([`be938be`](https://github.com/agent-of-empires/agent-of-empires/commit/be938bee6e667a266ebc01c518f3739bf614d38c))


### Other

- Bump version from 0.5.4 to 0.5.5 by [@njbrake](https://github.com/njbrake) ([`bc0b567`](https://github.com/agent-of-empires/agent-of-empires/commit/bc0b5677470f93a7c73c9d42a5a00cdb9ab6eda9))



### New Contributors

- [@jlamberts](https://github.com/jlamberts) made their first contribution in [#107](https://github.com/agent-of-empires/agent-of-empires/pull/107)

**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.5.4...v0.5.5
## [0.5.4](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.5.4) - 2026-01-19



### Bug Fixes

- **sandbox:** Always pull Docker image before creating container in [#104](https://github.com/agent-of-empires/agent-of-empires/pull/104) by [@njbrake](https://github.com/njbrake) ([`f051e0b`](https://github.com/agent-of-empires/agent-of-empires/commit/f051e0b53e449b63ca8de6bfc6b6cab8cf4b66eb))


### Other

- Bump package version to 0.5.4 by [@njbrake](https://github.com/njbrake) ([`2e5948e`](https://github.com/agent-of-empires/agent-of-empires/commit/2e5948edad27078561c6ad5399637fec03a53dd2))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.5.3...v0.5.4
## [0.5.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.5.3) - 2026-01-19



### Bug Fixes

- **tui:** Docker image row not being selected correctly in [#101](https://github.com/agent-of-empires/agent-of-empires/pull/101) by [@njbrake](https://github.com/njbrake) ([`ef839a9`](https://github.com/agent-of-empires/agent-of-empires/commit/ef839a93fc96b98111d821fe2b458935a69e9594))
- **sandbox,linux:** Use root user in dockerfile in [#102](https://github.com/agent-of-empires/agent-of-empires/pull/102) by [@njbrake](https://github.com/njbrake) ([`bb51051`](https://github.com/agent-of-empires/agent-of-empires/commit/bb5105135a6152c005c1d840bcb86e5bad12f41a))


### Other

- Bump package version to 0.5.3 by [@njbrake](https://github.com/njbrake) ([`4034eae`](https://github.com/agent-of-empires/agent-of-empires/commit/4034eae5817848881717c4c2eb0e7191db3849fc))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.5.2...v0.5.3
## [0.5.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.5.2) - 2026-01-19



### Other

- Bump package version to 0.5.2 by [@njbrake](https://github.com/njbrake) ([`0e28251`](https://github.com/agent-of-empires/agent-of-empires/commit/0e282515d9fa12f805d96fb514224495c6b657d0))
- Tmux styling in [#100](https://github.com/agent-of-empires/agent-of-empires/pull/100) by [@njbrake](https://github.com/njbrake) ([`35e9538`](https://github.com/agent-of-empires/agent-of-empires/commit/35e95386e68e2d399e3a54b9a3df7eab18206ccc))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.5.1...v0.5.2
## [0.5.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.5.1) - 2026-01-19



### Features

- Support XDG Base Dir in [#94](https://github.com/agent-of-empires/agent-of-empires/pull/94) by [@njbrake](https://github.com/njbrake) ([`e9d730e`](https://github.com/agent-of-empires/agent-of-empires/commit/e9d730ef95a3d2721cbaa24ad3aa666dd507ae29))
- **tui:** Make terminal coloring distinct in [#97](https://github.com/agent-of-empires/agent-of-empires/pull/97) by [@njbrake](https://github.com/njbrake) ([`c9b3388`](https://github.com/agent-of-empires/agent-of-empires/commit/c9b338867adfbbc3423eea57ddcc0c1351ef9bd8))
- **tui:** Cleaner display and viewing of release notes in [#98](https://github.com/agent-of-empires/agent-of-empires/pull/98) by [@njbrake](https://github.com/njbrake) ([`9aebc44`](https://github.com/agent-of-empires/agent-of-empires/commit/9aebc442d4438479feee5a5fb73835b99caa7ad6))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.5.0...v0.5.1
## [0.5.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.5.0) - 2026-01-18



### Bug Fixes

- **linux+docker:** Use UID 1000 for sandbox user to match host user permissions in [#83](https://github.com/agent-of-empires/agent-of-empires/pull/83) by [@njbrake](https://github.com/njbrake) ([`465cca3`](https://github.com/agent-of-empires/agent-of-empires/commit/465cca382bc650757c965f77d35abd893723b5ea))


### Features

- **TUI:** Terminal view via `t`! Paired terminal sessions for each agent in [#85](https://github.com/agent-of-empires/agent-of-empires/pull/85) by [@njbrake](https://github.com/njbrake) ([`1ef6611`](https://github.com/agent-of-empires/agent-of-empires/commit/1ef6611b9e664e01283aebd01b825a3428c05d90))


### Other

- Revise README description for clarity by [@njbrake](https://github.com/njbrake) ([`60599a1`](https://github.com/agent-of-empires/agent-of-empires/commit/60599a15b9689b90bd799fcd393426d5a27622e9))
- Terminal in [#89](https://github.com/agent-of-empires/agent-of-empires/pull/89) by [@njbrake](https://github.com/njbrake) ([`0a9a995`](https://github.com/agent-of-empires/agent-of-empires/commit/0a9a9952dadf814c0d010cca568ac8277f47fad0))
- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`3d2c74c`](https://github.com/agent-of-empires/agent-of-empires/commit/3d2c74c95b698905ef3dbfed9fc1670277a9b901))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.4.5...v0.5.0
## [0.4.5](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.4.5) - 2026-01-17



### Other

- Bump version from 0.4.3 to 0.4.5 by [@njbrake](https://github.com/njbrake) ([`9b1784c`](https://github.com/agent-of-empires/agent-of-empires/commit/9b1784c498b41dc9b6bcc0ad2821bf637ee39934))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.4.4...v0.4.5
## [0.4.4](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.4.4) - 2026-01-16



### Bug Fixes

- Fall back to attach-session when switch-client fails by [@njbrake](https://github.com/njbrake) ([`aafd218`](https://github.com/agent-of-empires/agent-of-empires/commit/aafd218087f175a8a71583bd8de272bded986119))
- **TUI:** Hang while docker container is spinning down and deleting  in [#73](https://github.com/agent-of-empires/agent-of-empires/pull/73) by [@njbrake](https://github.com/njbrake) ([`ff42af9`](https://github.com/agent-of-empires/agent-of-empires/commit/ff42af99ac5c8cad7ef16d3b2388cc62e19ef399))
- **tui:** Better handling of keyboard commands when deleting  in [#76](https://github.com/agent-of-empires/agent-of-empires/pull/76) by [@njbrake](https://github.com/njbrake) ([`48abf15`](https://github.com/agent-of-empires/agent-of-empires/commit/48abf15c4dc31ac82188dd379886181700395b1e))
- Delete container option should be wired into cli in [#78](https://github.com/agent-of-empires/agent-of-empires/pull/78) by [@njbrake](https://github.com/njbrake) ([`c07a3a9`](https://github.com/agent-of-empires/agent-of-empires/commit/c07a3a9651037bd932a48c36244bd1ddef7dfab9))


### Features

- **tui:** Welcome splash screen and 'whats changed' splash in [#74](https://github.com/agent-of-empires/agent-of-empires/pull/74) by [@njbrake](https://github.com/njbrake) ([`8466db6`](https://github.com/agent-of-empires/agent-of-empires/commit/8466db6b9103f7976401ffbf1a25f510c5a150fa))


### Other

- Dev images in [#67](https://github.com/agent-of-empires/agent-of-empires/pull/67) by [@njbrake](https://github.com/njbrake) ([`9af2573`](https://github.com/agent-of-empires/agent-of-empires/commit/9af25737969bac50952e7727800536de84767800))
- Options when deleting group; in [#75](https://github.com/agent-of-empires/agent-of-empires/pull/75) by [@njbrake](https://github.com/njbrake) ([`e5a3376`](https://github.com/agent-of-empires/agent-of-empires/commit/e5a3376352ca88e2aeeff16d989346b554505698))
- Metric reporting in [#77](https://github.com/agent-of-empires/agent-of-empires/pull/77) by [@njbrake](https://github.com/njbrake) ([`cfa9b24`](https://github.com/agent-of-empires/agent-of-empires/commit/cfa9b245f87103c33b77ae7b5fba9e897e682ca0))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.4.3...v0.4.4
## [0.4.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.4.3) - 2026-01-15



### Features

- **tui:** Toggle profiles with 'P' in [#63](https://github.com/agent-of-empires/agent-of-empires/pull/63) by [@njbrake](https://github.com/njbrake) ([`4f812eb`](https://github.com/agent-of-empires/agent-of-empires/commit/4f812ebaa0b49c6d8fa452bc636284db17fa026a))


### Other

- Faq in [#64](https://github.com/agent-of-empires/agent-of-empires/pull/64) by [@njbrake](https://github.com/njbrake) ([`24f670c`](https://github.com/agent-of-empires/agent-of-empires/commit/24f670c0ef4ee089ead8b0aa0cb3276f9961f22a))
- Bump version to 0.4.3 by [@njbrake](https://github.com/njbrake) ([`2b854cc`](https://github.com/agent-of-empires/agent-of-empires/commit/2b854cc0fcddac804a32215ada87f1d4bf03ef68))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.4.2...v0.4.3
## [0.4.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.4.2) - 2026-01-14



### Bug Fixes

- TUI show when. update available in [#62](https://github.com/agent-of-empires/agent-of-empires/pull/62) by [@njbrake](https://github.com/njbrake) ([`554eac9`](https://github.com/agent-of-empires/agent-of-empires/commit/554eac9c57de2a8a5c75a5c885e873580b501e89))


### Other

- Update AGENTS.md with commenting and testing guidelines by [@njbrake](https://github.com/njbrake) ([`4b9d646`](https://github.com/agent-of-empires/agent-of-empires/commit/4b9d646625dec4571de5499755beab143fe323ca))
- Bump version from 0.4.1 to 0.4.2 by [@njbrake](https://github.com/njbrake) ([`58feffd`](https://github.com/agent-of-empires/agent-of-empires/commit/58feffd0c60deb38ae18fc12b0a6b6459e2b4fb1))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.4.1...v0.4.2
## [0.4.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.4.1) - 2026-01-14



### Bug Fixes

- Longer help messages were cut off in [#57](https://github.com/agent-of-empires/agent-of-empires/pull/57) by [@njbrake](https://github.com/njbrake) ([`2247245`](https://github.com/agent-of-empires/agent-of-empires/commit/2247245fa44e19f4e45ffd9e25000b8e61993ab5))


### Features

- TUI sandbox has YOLO mode toggle in [#58](https://github.com/agent-of-empires/agent-of-empires/pull/58) by [@njbrake](https://github.com/njbrake) ([`ca0092f`](https://github.com/agent-of-empires/agent-of-empires/commit/ca0092f6ae361ce07af5825ba0460ee5bd5b8b53))
- Update demo script for Docker compatibility and improve demo tape timing in [#60](https://github.com/agent-of-empires/agent-of-empires/pull/60) by [@njbrake](https://github.com/njbrake) ([`217f267`](https://github.com/agent-of-empires/agent-of-empires/commit/217f26795f6f59e0599c95c1b1310b60fdf63ec0))


### Other

- Bump version to 0.4.1 by [@njbrake](https://github.com/njbrake) ([`a6f15f5`](https://github.com/agent-of-empires/agent-of-empires/commit/a6f15f5de82c7ac4b137999b0d001f57a4813d07))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.4.0...v0.4.1
## [0.4.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.4.0) - 2026-01-14



### Bug Fixes

- Tui slowness in [#52](https://github.com/agent-of-empires/agent-of-empires/pull/52) by [@njbrake](https://github.com/njbrake) ([`0d86120`](https://github.com/agent-of-empires/agent-of-empires/commit/0d861208baa0b0c888437673f60903d0dadbbed2))


### Features

- Include relative dir name when launching sandbox in [#47](https://github.com/agent-of-empires/agent-of-empires/pull/47) by [@njbrake](https://github.com/njbrake) ([`85b088d`](https://github.com/agent-of-empires/agent-of-empires/commit/85b088df3e312869f6b0b4baa0d9e952d2158f21))
- When you detach, cursor is set to that session in [#54](https://github.com/agent-of-empires/agent-of-empires/pull/54) by [@njbrake](https://github.com/njbrake) ([`99de9ce`](https://github.com/agent-of-empires/agent-of-empires/commit/99de9ceb935dae2314f42ecd4e7adefdf1f44bb9))
- Option to attach to existing worktree/branch in [#56](https://github.com/agent-of-empires/agent-of-empires/pull/56) by [@njbrake](https://github.com/njbrake) ([`a34ba02`](https://github.com/agent-of-empires/agent-of-empires/commit/a34ba02d49a9944ced94721b4104cb356f79188e))


### Other

- Badges in [#44](https://github.com/agent-of-empires/agent-of-empires/pull/44) by [@njbrake](https://github.com/njbrake) ([`002327e`](https://github.com/agent-of-empires/agent-of-empires/commit/002327e56b7d1e445fed8e98f7c21a5997706109))
- Sandbox_options in [#53](https://github.com/agent-of-empires/agent-of-empires/pull/53) by [@njbrake](https://github.com/njbrake) ([`2f8c1cc`](https://github.com/agent-of-empires/agent-of-empires/commit/2f8c1ccc97b6320227430e9012eb3b3498c3c1ad))
- Bump version to 0.4.0 by [@njbrake](https://github.com/njbrake) ([`9eb4457`](https://github.com/agent-of-empires/agent-of-empires/commit/9eb4457702203b0d466aa60e14ae530b0a7e8217))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.3.4...v0.4.0
## [0.3.4](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.3.4) - 2026-01-13



### Bug Fixes

- Doc deployment hang in [#42](https://github.com/agent-of-empires/agent-of-empires/pull/42) by [@njbrake](https://github.com/njbrake) ([`b3fcf1a`](https://github.com/agent-of-empires/agent-of-empires/commit/b3fcf1af9b600dea5803cc11688b3a11fab9d24a))


### Other

- Docs for launching parallel agents to plan out fixes for all issues in a repo in [#43](https://github.com/agent-of-empires/agent-of-empires/pull/43) by [@njbrake](https://github.com/njbrake) ([`2e65197`](https://github.com/agent-of-empires/agent-of-empires/commit/2e651975117aa0f10ec1baa9c05adbae7d46f5e2))
- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`772ad78`](https://github.com/agent-of-empires/agent-of-empires/commit/772ad78d85a0c4ce7f794ee67608c86b7e6ff025))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.3.3...v0.3.4
## [0.3.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.3.3) - 2026-01-13



### Bug Fixes

- Docker image don't be root in [#40](https://github.com/agent-of-empires/agent-of-empires/pull/40) by [@njbrake](https://github.com/njbrake) ([`76d8dec`](https://github.com/agent-of-empires/agent-of-empires/commit/76d8dece3efdb737e9d041c54d75652cf49910cc))


### Other

- Bump version from 0.3.2 to 0.3.3 by [@njbrake](https://github.com/njbrake) ([`cb4d67b`](https://github.com/agent-of-empires/agent-of-empires/commit/cb4d67ba804f2ae7be55175c83484c04a1341f93))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.3.2...v0.3.3
## [0.3.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.3.2) - 2026-01-13



### Other

- Github by [@njbrake](https://github.com/njbrake) ([`16a1735`](https://github.com/agent-of-empires/agent-of-empires/commit/16a1735d1940ad29b500ca36f9f3c6fc329d7caf))
- Github by [@njbrake](https://github.com/njbrake) ([`5dc83bb`](https://github.com/agent-of-empires/agent-of-empires/commit/5dc83bbc0479eb8b74c4064d173ef5032ab8c686))
- Delete assets/tui.png by [@njbrake](https://github.com/njbrake) ([`ba938b4`](https://github.com/agent-of-empires/agent-of-empires/commit/ba938b45eefc25e18c0f1c64956ec6d96388d73c))
- Enhance GIF generation script and demo assets in [#38](https://github.com/agent-of-empires/agent-of-empires/pull/38) by [@njbrake](https://github.com/njbrake) ([`c70012d`](https://github.com/agent-of-empires/agent-of-empires/commit/c70012d2e35f781645dcd585d74f10bff27d56d4))
- Update README with new features and installation info by [@njbrake](https://github.com/njbrake) ([`b5e9950`](https://github.com/agent-of-empires/agent-of-empires/commit/b5e995057d248b1972b174a2efcfbca54d323395))
- Bump version from 0.3.1 to 0.3.2 by [@njbrake](https://github.com/njbrake) ([`89d4b4c`](https://github.com/agent-of-empires/agent-of-empires/commit/89d4b4c9fc79322565d0ff5a456ec622529c766d))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.3.1...v0.3.2
## [0.3.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.3.1) - 2026-01-13



### Other

- Bump version to 0.3.1 by [@njbrake](https://github.com/njbrake) ([`f5891df`](https://github.com/agent-of-empires/agent-of-empires/commit/f5891df924f0fce68eb37b359f5c5a22afb5061e))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.3.0...v0.3.1
## [0.3.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.3.0) - 2026-01-13



### Features

- Dev release for faster compile in [#30](https://github.com/agent-of-empires/agent-of-empires/pull/30) by [@njbrake](https://github.com/njbrake) ([`044750e`](https://github.com/agent-of-empires/agent-of-empires/commit/044750e2bd5f63ecced4a77a0ca782bbe3687085))
- Docker sandboxing in [#32](https://github.com/agent-of-empires/agent-of-empires/pull/32) by [@njbrake](https://github.com/njbrake) ([`77e32fc`](https://github.com/agent-of-empires/agent-of-empires/commit/77e32fc560195960df42efe7b74da6e9e657197a))


### Other

- Update README with demo GIF and add script for GIF generation; introduce development documentation in [#28](https://github.com/agent-of-empires/agent-of-empires/pull/28) by [@njbrake](https://github.com/njbrake) ([`6c6ddeb`](https://github.com/agent-of-empires/agent-of-empires/commit/6c6ddeb20489d1694b433ac1b816dcb32bbe9475))
- Usage in [#29](https://github.com/agent-of-empires/agent-of-empires/pull/29) by [@njbrake](https://github.com/njbrake) ([`ab71474`](https://github.com/agent-of-empires/agent-of-empires/commit/ab714746305c09601619ddd9a9b59551c566320b))
- Help in [#34](https://github.com/agent-of-empires/agent-of-empires/pull/34) by [@njbrake](https://github.com/njbrake) ([`ccafa7e`](https://github.com/agent-of-empires/agent-of-empires/commit/ccafa7ec1676f93393361ef37840375cdc87a2e8))
- Extra details by [@njbrake](https://github.com/njbrake) ([`30b6b36`](https://github.com/agent-of-empires/agent-of-empires/commit/30b6b361210684363bcc0af0d347923ed59c2301))
- Agents update in [#36](https://github.com/agent-of-empires/agent-of-empires/pull/36) by [@njbrake](https://github.com/njbrake) ([`f54f088`](https://github.com/agent-of-empires/agent-of-empires/commit/f54f0886172b2d44596efcf7546b4fbee013e5d4))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.2.2...v0.3.0
## [0.2.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.2.2) - 2026-01-13



### Other

- Clean canonical path in [#24](https://github.com/agent-of-empires/agent-of-empires/pull/24) by [@njbrake](https://github.com/njbrake) ([`006c09f`](https://github.com/agent-of-empires/agent-of-empires/commit/006c09f544c2e36cbcc948c3ee909f7ad4c44ef0))
- Livecheck in [#25](https://github.com/agent-of-empires/agent-of-empires/pull/25) by [@njbrake](https://github.com/njbrake) ([`681b2c6`](https://github.com/agent-of-empires/agent-of-empires/commit/681b2c6ad184c327f670f801859e837ed8992e9b))
- File descriptor desync fix(#27) in [#27](https://github.com/agent-of-empires/agent-of-empires/pull/27) by [@njbrake](https://github.com/njbrake) ([`7970b01`](https://github.com/agent-of-empires/agent-of-empires/commit/7970b016c847836fb5ff0e118d8226b61add651b))
- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`b65b7cb`](https://github.com/agent-of-empires/agent-of-empires/commit/b65b7cb6a2356f3c9be2482490052a3f3814f810))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.2.1...v0.2.2
## [0.2.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.2.1) - 2026-01-13



### Other

- Bump version to 0.2.1 by [@njbrake](https://github.com/njbrake) ([`5d06ac8`](https://github.com/agent-of-empires/agent-of-empires/commit/5d06ac85ae80a40c6c2b8bd6930ce3d58cc5269c))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.2.0...v0.2.1
## [0.2.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.2.0) - 2026-01-13



### Features

- Evaluate worktree path when displaying in [#20](https://github.com/agent-of-empires/agent-of-empires/pull/20) by [@njbrake](https://github.com/njbrake) ([`0f4b157`](https://github.com/agent-of-empires/agent-of-empires/commit/0f4b157d869cae046308a4ce8e8c126c53e1bdad))


### Other

- Implement asynchronous update check and enhance UI for update notifications in [#21](https://github.com/agent-of-empires/agent-of-empires/pull/21) by [@njbrake](https://github.com/njbrake) ([`18e25ec`](https://github.com/agent-of-empires/agent-of-empires/commit/18e25ece9080725037ed2a87c6a25058bb489ac5))
- Badge in [#22](https://github.com/agent-of-empires/agent-of-empires/pull/22) by [@njbrake](https://github.com/njbrake) ([`16f7f1b`](https://github.com/agent-of-empires/agent-of-empires/commit/16f7f1bb97202824cfd54a41b3f845490359bc83))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.1.2...v0.2.0
## [0.1.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.1.2) - 2026-01-12



### Other

- Patch by [@njbrake](https://github.com/njbrake) ([`20a1c5d`](https://github.com/agent-of-empires/agent-of-empires/commit/20a1c5dcb586322f8def84d7821cf30ec7a92802))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.1.1...v0.1.2
## [0.1.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.1.1) - 2026-01-12



### Other

- Update dependencies and bump version to 0.1.1 by [@njbrake](https://github.com/njbrake) ([`12dc193`](https://github.com/agent-of-empires/agent-of-empires/commit/12dc193ed4b5db6f003b27366f4fe0a7e54b7fbe))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.1.0...v0.1.1
## [0.1.0](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.1.0) - 2026-01-12



### Bug Fixes

- Fix flicker by [@njbrake](https://github.com/njbrake) ([`85ddfe2`](https://github.com/agent-of-empires/agent-of-empires/commit/85ddfe218446aa681dd03f0a1bad07ec0574404c))


### Features

- Git worktrees for parallel agents in same git project in [#14](https://github.com/agent-of-empires/agent-of-empires/pull/14) by [@njbrake](https://github.com/njbrake) ([`ffd6244`](https://github.com/agent-of-empires/agent-of-empires/commit/ffd624446cabb8c1a9a6046ec7e6e505b4352789))


### Other

- Update README.md by [@njbrake](https://github.com/njbrake) ([`e0350d7`](https://github.com/agent-of-empires/agent-of-empires/commit/e0350d73b0ab2d6dd3cc41d5e6352ca33fd798e1))
- Opt to move faster in [#13](https://github.com/agent-of-empires/agent-of-empires/pull/13) by [@njbrake](https://github.com/njbrake) ([`14b112a`](https://github.com/agent-of-empires/agent-of-empires/commit/14b112ab34770ca88116ca4aacce1352083c19c0))
- Bump version to 0.1.0 by [@njbrake](https://github.com/njbrake) ([`9547961`](https://github.com/agent-of-empires/agent-of-empires/commit/9547961a1ab087f35f059ead8cfb06b0478e3a0d))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.12...v0.1.0
## [0.0.12](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.12) - 2026-01-12



### Features

- Status checker only looks at last 30 lines, not entire window in [#6](https://github.com/agent-of-empires/agent-of-empires/pull/6) by [@njbrake](https://github.com/njbrake) ([`085a9e3`](https://github.com/agent-of-empires/agent-of-empires/commit/085a9e355b58579942f5fbf9fcaae6f0afdf81c8))
- Implement session renaming functionality with a dedicated dialog in [#9](https://github.com/agent-of-empires/agent-of-empires/pull/9) by [@njbrake](https://github.com/njbrake) ([`3bea21f`](https://github.com/agent-of-empires/agent-of-empires/commit/3bea21f10461b6557def0a7d37051de66078b60e))


### Other

- Update tui.png asset with new design by [@njbrake](https://github.com/njbrake) ([`b6549e5`](https://github.com/agent-of-empires/agent-of-empires/commit/b6549e5f84e0fe4d441cd75cae8e8c244a2ca692))
- Bugs in [#11](https://github.com/agent-of-empires/agent-of-empires/pull/11) by [@njbrake](https://github.com/njbrake) ([`acd68ab`](https://github.com/agent-of-empires/agent-of-empires/commit/acd68ab0ddcad5d6cf0d3d99d7c0a2a76c333a11))
- Update Cargo.toml by [@njbrake](https://github.com/njbrake) ([`6d7d4ad`](https://github.com/agent-of-empires/agent-of-empires/commit/6d7d4ad26dc739f21c7e48f9cac291538d3f6d49))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.11...v0.0.12
## [0.0.11](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.11) - 2026-01-11



### Other

- Setup to be able to add more captures if issues with state are found by [@njbrake](https://github.com/njbrake) ([`d1d5eec`](https://github.com/agent-of-empires/agent-of-empires/commit/d1d5eec85ad4cb0c281980c701868514693e09d2))
- Symlink a CLAUDE.md by [@njbrake](https://github.com/njbrake) ([`847a03e`](https://github.com/agent-of-empires/agent-of-empires/commit/847a03eda946d5aa943c45c769a011a00e4c0786))
- Better styling for session selector by [@njbrake](https://github.com/njbrake) ([`9f2b8c7`](https://github.com/agent-of-empires/agent-of-empires/commit/9f2b8c7367ff3e4f7c4ab79e0bd137e52891dc34))
- Enhance styling in NewSessionDialog for improved focus indication and tool selection display by [@njbrake](https://github.com/njbrake) ([`2c3f157`](https://github.com/agent-of-empires/agent-of-empires/commit/2c3f15775f8635b35238b723ba551ec888bc2987))
- Bump version from 0.0.10 to 0.0.11 in Cargo.toml by [@njbrake](https://github.com/njbrake) ([`beb0c8a`](https://github.com/agent-of-empires/agent-of-empires/commit/beb0c8a4fc3c9cd43abf7028d4a6c3112c8c649b))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.10...v0.0.11
## [0.0.10](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.10) - 2026-01-10



### Features

- Add debug logging to preview rendering and remove unused window resizing functionality by [@njbrake](https://github.com/njbrake) ([`5f80f62`](https://github.com/agent-of-empires/agent-of-empires/commit/5f80f62fe70d7bc06eb5b276bf90dbf48ce9b7ae))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.9...v0.0.10
## [0.0.9](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.9) - 2026-01-10



### Features

- Add terminal fixture capture script and implement status detection tests for Claude Code and OpenCode by [@njbrake](https://github.com/njbrake) ([`09a1471`](https://github.com/agent-of-empires/agent-of-empires/commit/09a147188b104992395addeef52d16aaf59d6f0b))
- Update README for clarity and installation instructions, and add install script for easier setup by [@njbrake](https://github.com/njbrake) ([`1ba7bf0`](https://github.com/agent-of-empires/agent-of-empires/commit/1ba7bf0d2b33455ab69e12851afa3efcd59bf24b))


### Other

- Bump version from 0.0.8 to 0.0.9 by [@njbrake](https://github.com/njbrake) ([`d995d42`](https://github.com/agent-of-empires/agent-of-empires/commit/d995d42368b98fe7c90f945251292777d5cfee5c))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.8...v0.0.9
## [0.0.8](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.8) - 2026-01-10



### Features

- Update TUI image asset to improve visual representation by [@njbrake](https://github.com/njbrake) ([`f516e46`](https://github.com/agent-of-empires/agent-of-empires/commit/f516e460bbbb224303a392661e43cc7d27b74602))
- Bump version to 0.0.8, add random title generation using Age of Empires civilizations, and enhance session management with logging improvements by [@njbrake](https://github.com/njbrake) ([`b3850c3`](https://github.com/agent-of-empires/agent-of-empires/commit/b3850c394c3a6b68f232c1b0d7a9db7a6f6bfb0b))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.7...v0.0.8
## [0.0.7](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.7) - 2026-01-10



### Features

- Add support for tool availability detection, enhance session management with error handling, and improve README with mobile SSH client instructions by [@njbrake](https://github.com/njbrake) ([`7ae3e7e`](https://github.com/agent-of-empires/agent-of-empires/commit/7ae3e7ec36909b1ea6e148d27dd5e1620e012e28))
- Add cargo-husky for pre-commit hooks and improve ConfirmDialog with comprehensive unit tests by [@njbrake](https://github.com/njbrake) ([`b74dc08`](https://github.com/agent-of-empires/agent-of-empires/commit/b74dc088968a321ec91404d6000d03c32528e3c6))
- Implement comprehensive unit tests for session management, group handling, and UI interactions in TUI components by [@njbrake](https://github.com/njbrake) ([`f240bd0`](https://github.com/agent-of-empires/agent-of-empires/commit/f240bd0d653fecb4ab2517aefa9201541217e292))


### Other

- Image by [@njbrake](https://github.com/njbrake) ([`f16ba2b`](https://github.com/agent-of-empires/agent-of-empires/commit/f16ba2b801dc1ccc810ead68c363d3dd49ba9b66))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.6...v0.0.7
## [0.0.6](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.6) - 2026-01-09



### Other

- Version 0.0.5 by [@njbrake](https://github.com/njbrake) ([`b5caa6a`](https://github.com/agent-of-empires/agent-of-empires/commit/b5caa6a59335ad1349dd0c93b93020838760a895))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.5...v0.0.6
## [0.0.5](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.5) - 2026-01-09



### Other

- Fmt by [@njbrake](https://github.com/njbrake) ([`ad49990`](https://github.com/agent-of-empires/agent-of-empires/commit/ad499909de84947e9be603e32a0ad2a0076684de))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.4...v0.0.5
## [0.0.4](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.4) - 2026-01-09



### Bug Fixes

- Correct GitHub username to njbrake in all URLs by [@njbrake](https://github.com/njbrake) ([`87c95b6`](https://github.com/agent-of-empires/agent-of-empires/commit/87c95b6d078d10227727066c3db931569e7d5f9a))


### Features

- Enhance README with tmux usage instructions, update default tool to 'claude', and improve command detection logic for empty commands. Add new content detection for 'claude' in session management. by [@njbrake](https://github.com/njbrake) ([`99f2bfc`](https://github.com/agent-of-empires/agent-of-empires/commit/99f2bfc76cee5a00c85038c20f6485f8e39fdf49))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.3...v0.0.4
## [0.0.3](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.3) - 2026-01-09



### Bug Fixes

- Release workflow artifact handling, bump to 0.0.3 by [@njbrake](https://github.com/njbrake) ([`dd2cb86`](https://github.com/agent-of-empires/agent-of-empires/commit/dd2cb8638668bb422dd721421e87789278ae72ff))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.2...v0.0.3
## [0.0.2](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.2) - 2026-01-09



### Other

- Format by [@njbrake](https://github.com/njbrake) ([`17e2fa1`](https://github.com/agent-of-empires/agent-of-empires/commit/17e2fa11742dbc1e4f26d607af0993deae6e3645))
- Refactor update-formula.sh to simplify SHA256 hash retrieval and update output format for Homebrew formula. Improve CLI output formatting in list.rs and mcp.rs, and enhance path shortening logic in multiple files. Remove unnecessary logging in tmux/session.rs and streamline session management in tui components. by [@njbrake](https://github.com/njbrake) ([`2afbb5e`](https://github.com/agent-of-empires/agent-of-empires/commit/2afbb5e9275c4ca1307452a1a31a989e98a7562c))


**Full Changelog**: https://github.com/agent-of-empires/agent-of-empires/compare/v0.0.1...v0.0.2
## [0.0.1](https://github.com/agent-of-empires/agent-of-empires/releases/tag/v0.0.1) - 2026-01-09



### Features

- Add CI/CD and release workflows by [@njbrake](https://github.com/njbrake) ([`e55b82e`](https://github.com/agent-of-empires/agent-of-empires/commit/e55b82e193702905e7f88e39dd1e537feecee744))


### Other

- Initial commit by [@njbrake](https://github.com/njbrake) ([`dfdb22d`](https://github.com/agent-of-empires/agent-of-empires/commit/dfdb22d60a4e0339a81d9bab838e5cec97421d0f))
- Claude status by [@njbrake](https://github.com/njbrake) ([`c1e2293`](https://github.com/agent-of-empires/agent-of-empires/commit/c1e229367432d11211cd18f7bad45af27b1eab6e))
- Add repository guidelines, update binary name to 'aoe', and remove deprecated files. Implement process state detection for Linux and macOS, and enhance session management features. Update documentation and tests accordingly. by [@njbrake](https://github.com/njbrake) ([`48ccc07`](https://github.com/agent-of-empires/agent-of-empires/commit/48ccc079a60d3617ef3016a98865238d509a0799))



### New Contributors

- [@njbrake](https://github.com/njbrake) made their first contribution in [#](https://github.com/agent-of-empires/agent-of-empires/pull/)


