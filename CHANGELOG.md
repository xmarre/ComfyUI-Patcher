# Changelog

All notable changes to ComfyUI Patcher are documented here. Earlier release notes
remain available on the [GitHub Releases](https://github.com/xmarre/ComfyUI-Patcher/releases) page.

## [0.1.34] - 2026-12-22

### Changed

- Fetch the tracked base and all enabled PR overlays over one connection when a stack is updated or edited. Previously, the preflight check and the checkout each fetched every PR separately, with two requests per PR.
- Build and verify the overlay stack once and check out that exact result, instead of merging every PR again after the preflight check. A pushed commit can no longer change the stack between the check and the checkout.
- Update repositories without overlays with one fetch instead of two.
- Find an existing copy of a custom node before installation by reading only the remote URL of each installed checkout, several at a time. Previously, every directory was fully inspected in sequence and the complete GitHub page of every installed node was downloaded. Renamed repositories are still recognized.
- Load the custom node registry view with the same concurrent inspection.
- Skip the Comfy Kitchen runtime check after a custom node or ComfyUI operation that has no dependencies to install.

### Fixed

- Do not remember a failed rename lookup for the rest of the session, which could hide an installed copy of a renamed repository.

### Validation and limitations

- [PR #90](https://github.com/xmarre/ComfyUI-Patcher/pull/90) passed Windows and Linux CI. Regression tests cover the shared fetch, stack preparation, changed submodules, untracked files, conflicts, discovery of installed custom nodes and renamed repositories.
- On Linux, the Git steps for a stack of five PRs took 1.4 seconds instead of 8.2. Timing in a live WSL installation remains unverified.
- The first custom node installation or registry view in a session still sends one request per installed node to GitHub to recognize renamed repositories.
- If one enabled PR no longer exists on GitHub, the shared fetch fails for the whole stack.

## [0.1.33] - 2026-12-21

### Fixed

- Report a failed native compile command immediately during Comfy Kitchen builds instead of appearing idle while the remaining compiler jobs finish. Show the failed file at the start of the operation error.
- Retry a Comfy Kitchen build once with half the native jobs when a compiler process crashes or is killed. Ordinary compile errors are not retried.
- Roll back a failed Kitchen update when the previous source checkout and installed runtime already came from different revisions. An unchanged runtime stays in place, and stashed local changes are restored.

### Validation and limitations

- [PR #88](https://github.com/xmarre/ComfyUI-Patcher/pull/88) passed Windows and Linux CI. Regression tests cover immediate crash reporting, crash classification and the single retry with fewer jobs.
- The rollback change has no end-to-end test.
- A reproducible compiler crash still fails the build after the retry.

## [0.1.32] - 2026-12-21

### Fixed

- Bound Git network commands and Comfy Kitchen runtime inspection so an unresponsive connection, credential prompt or Python import fails the operation instead of leaving it running indefinitely. For WSL installations the limit also applies to the Linux process.
- Log target resolution, fetches, PR checks, runtime inspection and checkpoint creation before a repository update changes the checkout.
- Remove leftover checkouts of submodules that the selected revision no longer contains, which made the repository appear dirty and blocked later Comfy Kitchen operations. Checkouts with modified, untracked or ignored files are kept and reported. The submodule's Git data is retained.

### Validation and limitations

- [PR #86](https://github.com/xmarre/ComfyUI-Patcher/pull/86) passed Windows and Linux CI. Regression tests cover an unresponsive server, the WSL command layout, submodule removal and recovery, and preservation of local files, independent clones and linked worktrees.
- The complete command path from Windows into a live WSL installation remains unverified.
- Local Git commands, dependency installs and Kitchen builds have no time limit.

## [0.1.31] - 2026-12-10

### Fixed

- Synchronize Impact Pack's bare upstream SAM2 Git dependency against the selected ComfyUI PyTorch environment rather than creating a second isolated PyTorch build environment. Reuse an installed SAM2 distribution only when its Git origin and commit match upstream HEAD. Preserve the installed PyTorch, torchvision and torchaudio versions during dependency resolution; resolve SAM2's transitive dependencies with the other requirements. Other source dependencies retain their ordinary build isolation.

### Validation and limitations

- [PR #85](https://github.com/xmarre/ComfyUI-Patcher/pull/85) passed Windows and Linux CI. Regression tests cover installation, revision reuse, runtime constraints and cleanup.
- Actual SAM2 CUDA compilation in a live WSL ComfyUI installation remains unverified.

## [0.1.30] - 2026-12-10

### Added

- Choose CUDA targets for the GPUs visible to each managed installation, use upstream targets, or provide a custom target list.
- Configure compiler and wheel cache sizes, set native build parallelism, or request a clean build from Kitchen build settings.

### Fixed

- Isolate managed Comfy Kitchen source builds from the checkout and pin recursive submodules and build dependencies. Revalidate cached artifacts before installation and preserve checkpoint recovery.
- Reuse compatible CMake state and completed wheels with Kitchen source revisions that implement the versioned local build-input contract. Existing revisions can use target selection and compatible ccache.

### Validation and limitations

- [Patcher #83](https://github.com/xmarre/ComfyUI-Patcher/pull/83) passed Windows and Linux CI. The CUDA 13 fixture verified compiler caching, incremental object reuse, and restoration from the completed-wheel cache.
- Persistent native and wheel reuse require a supported CUDA toolchain, Ninja, and the build-input contract introduced in [Comfy Kitchen #406](https://github.com/Comfy-Org/comfy-kitchen/pull/406).
- Native Blackwell validation under WSL remains pending for optimized kernel output and overlay recovery.

## [0.1.29] - 2026-11-29

### Fixed

- Clean up generated frontend lockfile changes after dependency synchronization fails, before attempting to restore the previous checkout. The original dependency error remains visible, including when cleanup also fails.
- Include bounded standard output and standard error in dependency failure diagnostics, including failed pnpm self-heal retries. This preserves compiler errors emitted to standard output.

### Validation and limitations

- [PR #81](https://github.com/xmarre/ComfyUI-Patcher/pull/81) passed [Windows CI](https://github.com/xmarre/ComfyUI-Patcher/actions/runs/46265406933): 87 Rust tests, seven Python tests, frontend build and Rust backend build.
- The lockfile cleanup retains its existing safety restriction to lockfile-only worktree changes. Automatic checkout rollback does not rebuild the previous frontend dependency tree.

## [0.1.28] - 2026-11-11

This release makes pull-request overlay changes transactional in ComfyUI Patcher. Users can select the final overlay stack before rebuilding a managed repository, including retiring several PRs already merged upstream or changing dependent stacked PRs together.

### Changed

- Managed repository cards now stage PR additions, activation toggles, reordering, individual removals, and **Remove all** without changing the checkout. **Apply selection** executes the complete chosen stack once; **Discard changes** restores the tracked selection. Draft selections are local to the current application session.
- The backend validates the final ordered stack, so temporary dependencies broken during editing are never materialized. New PRs retain their GitHub-declared base/head relationships; unrelated disabled legacy overlays do not require metadata hydration to apply an otherwise valid stack.
- Before applying a selection, Patcher rechecks the saved base and ordered overlay activation snapshot under the repository lock. Concurrently changed selections fail with a conflict instead of silently overwriting newer tracking changes.
- Applying a selection uses the existing checkpointed materialization and rollback mechanism. Invalid final selections fail during validation without applying intermediate states. If application fails, the editor retains the draft.
- Operation completion is checked through events and status polling. After success, the repository view refreshes before editing is unlocked; refresh errors provide a retry instead of exposing stale tracking information.

### Validation and limitations

- [PR #79](https://github.com/xmarre/ComfyUI-Patcher/pull/79) was squash-merged after [Windows CI](https://github.com/xmarre/ComfyUI-Patcher/actions/runs/43082630990) passed the frontend build, Python dependency regression tests, 84 Rust tests, and Rust backend build. Three review findings were addressed and their threads resolved.
- Real-world ComfyUI checkout and Windows/WSL runtime behavior have not been exercised by these CI checks. The release preserves the established dependency-sync behavior and uses the existing recovery path; actual installed-workflow validation remains outstanding.

## [0.1.27] - 2026-10-23

This release preserves an active Comfy Kitchen source override during ordinary ComfyUI core and custom-node dependency updates, avoiding repeated CUDA compilation when the managed Kitchen revision is unchanged.

### Fixed

- Core/custom-node Python requirements synchronization removes explicit `comfy-kitchen` dependencies from temporary requirement/constraint copies and constrains the resolver to the source-managed package version. Original ComfyUI and node manifests remain untouched; incompatible transitive requirements fail instead of silently replacing the managed build.
- **Update all** retains a verified Kitchen wheel when the selected base and enabled PR heads are unchanged, rather than replaying identical merge commits and rebuilding the CUDA extension.
- Errors in the unchanged-Kitchen preflight are logged and handled through the existing per-repository update path, preserving finalization, aggregated failure reporting and restart ordering.
- Explicit Kitchen updates, source changes, restore-to-upstream actions, and existing provenance/rollback behavior remain available.

### Validation and limitations

- [PR #76](https://github.com/xmarre/ComfyUI-Patcher/pull/76) includes Python regression tests for direct/nested requirement filtering, constraints, cleanup and error cases, and Rust coverage of protected dependency invocation.
- Windows CI passed on [PR #76](https://github.com/xmarre/ComfyUI-Patcher/pull/76) at source head `5f1079cc8f6c11d0ad4838350e89f9bb3b2300fe`, including the frontend build, Kitchen Python regression tests, Rust tests, and backend build.
- Live WSL/Conda/CUDA validation against an installed ComfyUI has not been performed. Independent external package installation can still replace Kitchen; the existing source reassertion path may rebuild it in that situation. The managed wheel is not persistently cached.

## [0.1.26] - 2026-10-18

This maintenance release makes dependency-sync failures diagnosable, including frontend builds that emit TypeScript compiler errors to standard output.

### Fixed

- Failed dependency steps now report **both stdout and stderr**, labeled separately, including failures from pnpm dependency self-heal and build retries.
- Each captured stream is limited to its most recent 24,000 characters with an explicit truncation marker; large compiler output no longer produces unbounded persisted error messages.
- Frontend typecheck errors previously hidden behind the TypeScript-native bridge banner and a generic exit code now include the actual `TSxxxx` diagnostics when emitted to stdout.

### Validation and scope

- [PR #71](https://github.com/xmarre/ComfyUI-Patcher/pull/71) was squash-merged after Windows CI passed the frontend build, Rust backend tests and Rust backend build.
- Regression coverage checks stdout-only TypeScript errors, dual output streams, and truncation of large diagnostic output.
- The user-reported `main + #14897 + #10841` ComfyUI frontend overlay build failure was separately traced to stale test code in frontend [PR #14897](https://github.com/Comfy-Org/ComfyUI_frontend/pull/14897) and corrected there; this Patcher release improves reporting, not frontend runtime behavior.

## [0.1.25] - 2026-10-15

### Fixed

- A moved or rebased open PR no longer necessarily blocks the entire overlay stack when GitHub's temporary pull-request test-merge ref is missing or stale. Patcher verifies the current PR head and declared base, fetches that declared branch, and reconstructs the PR-only delta.
- Sequential conflict previews, untracked-path checks, and materialization share the recovered snapshot. PR heads already integrated into the selected stack still remain no-ops even if their old base branch was removed.
- The stored PR head identity is updated after successful materialization, allowing subsequent unrelated overlays to use the current tracked state.

### Safety

- Recovery never merges PR ancestry into the tracked base. A retargeted PR, unavailable base branch, unverifiable current GitHub metadata, or unrelated commit history is a conflict rather than a guessed patch origin.
- Regression coverage includes moved heads, sequential unrelated PRs, excluded newer-upstream commits, and missing declared-base branches. Installed-workflow verification remains pending.

## [0.1.24] - 2026-10-12

This maintenance release corrects the CUDA compiler selected when ComfyUI Patcher rebuilds a managed Comfy Kitchen source overlay for a WSL-backed Conda installation. In the reported environment, the managed build found Ubuntu's CUDA 11.5 instead of CUDA 13 already installed in the selected `comfy312` interpreter, and failed before native compilation.

### Fixed

- Managed Kitchen wheel builds now discover the compatible CUDA 13 NVCC packaged in the **selected Python environment** and propagate `CUDA_HOME`, `CUDACXX`, and an NVCC-first `PATH` to the isolated pip/PEP 517 build and CMake subprocesses.
- `wsl.exe --exec` no longer implicitly relies on interactive Conda activation to select the correct CUDA compiler. On Windows or without a supported environment-local toolkit, the existing compiler resolution behavior is retained.
- Repository overlays, wheel provenance checking, runtime reinstallation and checkpoint rollback remain unchanged. Other Python dependency builds are unaffected.

### Validation and scope

- [PR #66](https://github.com/xmarre/ComfyUI-Patcher/pull/66): Windows frontend build, Rust backend tests and Rust backend compilation passed before merge.
- The packaged toolchain bootstrap is covered by the Rust Kitchen wheel-command planning test. The original CUDA 11.5 failure occurred before CUDA source compilation; a successful managed build with the owner's CUDA 13 installation still needs confirmation.
- This release changes **ComfyUI Patcher only**. It does **not** establish that [comfy-kitchen PR #242](https://github.com/Comfy-Org/comfy-kitchen/pull/242) compiles or corrects native H3 attention.

## [0.1.23] - 2026-10-09

This maintenance release fixes managed PR overlay retirement after pull requests are merged into an advancing upstream branch. It prevents redundant overlays from blocking stack updates when GitHub retires temporary pull-request test-merge references.

### Fixed

- A PR overlay whose exact head is already reachable from the selected base is treated as integrated. Rebuilding the stack does not reapply that PR, depend on its retired test-merge reference, or import unrelated ancestry.
- Already captured, matching PR base snapshots survive disappearance of GitHub's test-merge ref. A changed PR head invalidates a mismatching snapshot.
- Sequential previews and changed-path preflight agree with materialization for integrated overlays. Merged child PRs are checked against the selected repository base rather than an outdated parent PR branch, avoiding false conflicts with untracked files.

### Safety and validation

- Unmerged or divergent PRs still require verifiable provenance; missing or mismatching snapshots fail closed. A squash merge is not necessarily detectable through PR-head ancestry alone.
- Regression coverage covers merged-PR retirement, a mixed merged/open overlay stack, merged child PRs, and stale snapshot invalidation.
- [PR #64](https://github.com/xmarre/ComfyUI-Patcher/pull/64): Windows CI passed at the exact merged commit (70 Rust tests, frontend build, backend build). Real installed-node verification remains outstanding.


## [0.1.22] - 2026-09-28

This hotfix completes pnpm dependency-graph recovery for stale link states that v0.1.21's forced reinstall could detect but could not repair.

### Fixed

- If a forced frozen-lockfile reinstall is followed by the same missing-package failure from inside `node_modules/.pnpm/`, Patcher now removes the generated frontend `node_modules` tree, performs one clean frozen-lockfile install, and retries the build once.
- WSL-backed frontend dependency trees are removed inside the owning Linux distribution, avoiding Windows-side traversal of pnpm's Linux symlink graph.
- A terminal clean-recovery failure now reports the observed Node version, pnpm version, and repository `packageManager` declaration.

### Validation

- A controlled current-ComfyUI-Frontend reproduction removed the hidden `@vue/compiler-sfc` peer link and produced the same `local-pkg@1.2.1` module-resolution failure reported in production.
- `pnpm install --frozen-lockfile --force` reproduced v0.1.21's failure to repair that state; deleting `node_modules` and reinstalling from the unchanged frozen lockfile restored the full frontend build.
- Patcher's Windows frontend build, Rust test suite, and Rust backend build pass with the new bounded clean-reinstall escalation.

## [0.1.21] - 2026-09-28

This hotfix makes managed pnpm frontend rebuilds recover from stale or incomplete virtual-store dependency links without masking real source or type errors.

### Fixed

- Frontend dependency sync now recognizes build failures where a missing-package diagnostic originates from inside pnpm's installed `node_modules/.pnpm/` graph.
- When that narrow integrity failure occurs after an apparently successful install, Patcher performs one forced frozen-lockfile reinstall and retries the build exactly once.
- Source/config missing imports, TypeScript failures, and unrelated build errors continue to fail immediately instead of entering dependency recovery.

### Safety

- Recovery retains frozen-lockfile semantics, so the managed frontend's dependency graph is repaired without rewriting its lockfile.
- The recovery path is bounded to one reinstall and one build retry; it cannot loop indefinitely.
- Regression coverage includes the observed WSL `@vue/compiler-sfc` / `local-pkg` failure, Windows-style pnpm paths, misleading pnpm stack frames on source-level errors, and unrelated TypeScript failures.

## [0.1.20] - 2026-09-14

This hotfix makes stacked PR overlays preserve the explicitly tracked base revision instead of inheriting unrelated newer upstream ancestry from a PR head.

### Fixed

- PR overlay materialization now applies only the branch-point delta against a validated GitHub test-merge base snapshot, rather than merging the entire PR head ancestry into `patcher/stack`.
- Overlay changed-file preflight uses the same branch-point semantics as materialization.

### Safety

- Patcher verifies that the captured test-merge head exactly matches the fetched PR head and fails closed when the base snapshot is missing or stale.
- Synthetic overlay commits are single-parent commits rooted in the tracked stack and record the PR number, captured base snapshot, and PR head for provenance.
- Regression coverage proves that a PR based on newer upstream can contribute its intended feature changes without silently advancing the tracked base, and that sequential conflict preflight leaves the managed worktree untouched.

## [0.1.19] - 2026-09-10

This release adds first-class management for the official `Comfy-Org/comfy-kitchen` source project, keeping its Git checkout and the compiled Python runtime coherent under the same patch/update/rollback lifecycle as the rest of ComfyUI Patcher.

### Added

- Added first-class Comfy Kitchen management as a separate repository/runtime layer, including official-source target resolution, stacked PR support, recursive submodule initialization, source-wheel materialization, and runtime provenance tracking.
- Added an installation-level Kitchen runtime probe and UI that reports installed/import state independently of whether a source checkout is managed.
- Added durable **Restore ComfyUI Kitchen** behavior that returns runtime ownership to the requirement declared by the current ComfyUI checkout without deleting the source checkout.

### Fixed

- Patcher-owned root `.patcher-build` output is excluded from meaningful Git dirtiness without hiding similarly named or nested user paths, preventing interrupted/interleaved Kitchen builds from triggering false dirty-worktree strategies.
- Pending Kitchen preview requests are invalidated after installation registration/update and successful source installation so stale asynchronous previews cannot repopulate cleared UI state.

### Safety

- Patcher reasserts an active managed Kitchen source build after Patcher-controlled Python dependency installs replace it, defers that reassertion to one final Kitchen pass during installation-wide operations, and blocks Start/Restart when active Kitchen runtime provenance is incoherent.
- Kitchen Untrack preserves the currently installed runtime while stopping future source reassertion; Disable/Uninstall restore the requirement owned by the current ComfyUI checkout first and recover the previous source runtime if a later lifecycle mutation fails.
- Kitchen rollback/checkpoint restore includes runtime materialization state; Restore ComfyUI Kitchen retains dirty-worktree recovery data without leaving the user's checkout stashed, and inactive source checkouts no longer expose tracked Update actions. Failed fresh source installs clean up only operation-owned state and preserve/restore retained pre-existing paths.
- A failed first Kitchen source build preserves an unchanged pre-existing unmanaged runtime; ComfyUI requirement restoration is reserved for failed attempts that changed or could not verify that runtime.

## [0.1.18] - 2026-08-30

This hotfix restores exact sequential PR-stack preflight on Git versions that only provide the legacy three-argument `git merge-tree` interface.

### Fixed

- Removed the v0.1.17 dependency on `git merge-tree --write-tree`, which fails on older Git with `usage: git merge-tree <base-tree> <branch1> <branch2>`.
- Sequential preflight now uses short-lived linked worktrees and the same real `git merge --no-ff` operation used by stack materialization.
- Clean preview merges advance through their actual merge-commit HEAD, preserving exact accumulated ancestry for the next overlay.
- Conflicting preview merges report Git's actual unmerged paths.
- Temporary preflight worktrees are removed and pruned on clean merge, conflict, merge failure, and synthetic-HEAD lookup failure; cleanup failures are surfaced explicitly.

### Safety

- Preflight does not modify the managed checkout or the `patcher/stack` branch.
- No automatic `ours`/`theirs` conflict resolution is introduced.

### Tests

- Added an integration-style Git regression test that performs two sequential sibling-PR merges, confirms the second conflict is detected against the accumulated first merge, checks the conflicting file path, and verifies the managed worktree HEAD/status/worktree list remain unchanged.

## [0.1.17] - 2026-08-30

This hotfix makes PR-stack conflict preflight model the exact sequential merge that materialization will perform.

### Changed

- Stack conflict probing now uses `git merge-tree --write-tree` to virtually merge enabled overlays in their real materialization order.
- Every clean virtual merge is represented by a synthetic merge commit, so the next overlay is checked against the accumulated tree and ancestry rather than only against its declared base.
- The same exact sequential probe is used by both action preview and apply preflight.

### Fixed

- Fixed sibling overlays that each merge cleanly into the tracked base passing preflight even when they conflict with each other when applied sequentially.
- Sequential stack conflicts are now detected before checkpoint creation or checkout mutation.
- Conflict errors identify the offending PR and the actual conflicting file paths instead of exposing only the raw failing `git merge` command.
- If refs change after preflight and a real materialization merge still conflicts, Patcher now collects unmerged paths before aborting and reports those files.

### Safety

- Patcher does not auto-resolve overlapping PR content with `ours`, `theirs`, or another lossy merge strategy.
- The sequential probe does not modify the checked-out worktree; it only uses preview refs and temporary dangling Git objects.

## [0.1.16] - 2026-08-30

This hotfix makes pull-request resolution resilient to transient GitHub/network failures while keeping same-repository overlays on the local git topology path whenever possible.

### Changed

- Same-repository PR resolution now refreshes only the exact base, pull-head, and pull-merge refs required for topology; a broad `git fetch origin` is now best-effort branch-name enrichment rather than a prerequisite.
- Stacked child PR bases can now be identified directly from earlier tracked-overlay head SHAs before remote branch-name lookup.
- GitHub REST metadata requests retry bounded transient connection/request/timeout failures, HTTP 429, and 5xx responses.

### Fixed

- Fixed valid PR overlays, including Spectrum PR #91, failing immediately when a transient local git refresh pushed resolution onto a one-shot GitHub API request.
- Same-repo pull/base ref fetches now retry before falling back to REST.
- If both local git resolution and the GitHub API fallback fail, the operation now reports both causes instead of hiding the local failure behind a generic API transport error.
- Legacy overlay dependency-metadata hydration now uses the same resilient local-first resolution behavior.

## [0.1.15] - 2026-08-29

This hotfix makes WSL-backed command execution argv-safe so Git arguments are no longer reinterpreted by a Linux shell.

### Fixed

- Internally translated WSL commands now use `wsl.exe --exec`, which executes the target Linux binary without routing the command through the default shell.
- Git arguments containing shell metacharacters are now passed intact, including the stacked-PR branch lookup format `--format=%(refname:short)`.
- Stacked-PR preflight on WSL-backed installations no longer fails with `/bin/bash: syntax error near unexpected token '('` while resolving remote branches.

### Tests

- Added a regression test using the exact failing `for-each-ref --format=%(refname:short)` argument and SHA, asserting the constructed WSL command uses `--exec` and preserves every Git argument separately.

## [0.1.14] - 2026-08-29

This patch release adds dependency-aware support for pull requests stacked on other pull-request branches.

### Added

- Added proper stacked-PR overlay support: a PR may target the tracked repository base or the head branch of an earlier enabled PR overlay.
- Added dependency validation for stacked overlays, including parent-before-child ordering and repository-aware branch identity.
- Added local git topology resolution for same-repository stacked PRs using GitHub pull head/test-merge refs, with GitHub API metadata as a fail-safe fallback.
- Added focused regression coverage for multi-level stacks, disabled prerequisites, invalid ordering, ambiguous intermediate bases, repository collisions, and legacy metadata enrichment.

### Changed

- Dirty-worktree collision preflight now computes each stacked PR's incoming changes from its declared dependency base.
- Conflict preview now probes each PR against its actual declared dependency instead of treating every overlay as independent from the repository base.
- Older locally-resolved overlays are enriched from unambiguous local git refs first, preserving the existing API/rate-limit-safe resolution path.

### Fixed

- Fixed valid stacked PRs being rejected with errors such as `PR overlays for this repo must target base branch 'main'` when a child PR correctly targets its parent PR branch.
- Fixed stack edit operations allowing dependency-invalid states to reach checkpoint or checkout mutation.
- Fixed dependency matching from guessing when branch or repository identity is ambiguous; ambiguous relationships now fail closed.

## [0.1.13] - 2026-08-15

This patch release makes tracked-repository recovery precise so reconciliation repairs only the repositories that actually need it.

### Changed

- Reconciliation warnings now expose a **Repair this repo** action for each tracked repository currently flagged as dirty or drifted.
- The bulk recovery action now hard-resets only the currently flagged repair set and explicitly states how many other tracked repositories will remain untouched.

### Fixed

- Repairing reconciliation drift no longer hard-resets every tracked repository in an installation when only one or a few repositories need recovery.
- Unrelated managed repositories no longer receive recovery operations or checkpoints during normal reconciliation repair.

## [0.1.12] - 2026-08-08

This patch release makes UI state updates immediate after repository operations, even for large WSL installations.

### Changed

- Normal installation-detail refreshes now read durable reconciliation snapshots from SQLite instead of rescanning every repository.
- Explicit reconciliation scans custom-node repositories with bounded concurrency while keeping database writes deterministic.
- Windows CI now runs all Rust unit tests before the production backend build.

### Fixed

- Completed installs, updates, repairs, and removals no longer remain invisible while queued full-repository scans finish.
- Operation progress events no longer create a storm of redundant detail rescans.
- Reconciliation diagnostics and timestamps persist across cheap UI reads.
- Manual reconciliation no longer races active repository mutations or allows stale in-flight reads to overwrite its result.

## [0.1.11] - 2026-08-08

This patch release fixes managed-repository updates and reconciliation failures reported in v0.1.10.

### Changed

- Repository mutations launched from the UI now preserve dirty worktrees with the stash strategy, including bulk updates, tracked-target changes, overlay edits, and custom-node adoption.
- GitHub repository, branch, and commit targets now follow repository rename redirects before remote identity validation, including the API fallback path.

### Fixed

- Preserved tracked local configuration changes, such as `ffmpeg_config.ini`, across repository materialization and dependency synchronization.
- Reapplied saved worktrees by immutable stash commit SHA and retained the recovery stash when race-free deletion could not be guaranteed, preventing a shifted `stash@{n}` from deleting unrelated user work.
- Explicit **Reconcile** now removes stale managed custom-node records when their directories have been deleted, while retaining missing core/frontend records and existing non-Git paths as actionable warnings.

## [0.1.10] - 2026-08-08

This cumulative maintenance release contains every merged change since v0.1.9.

### Added

- Added installation reconciliation with live on-disk repo status, warnings, changed-file details, dependency drift, and last-scan timestamps.
- Added previews for target changes and tracked updates, including commits, file changes, dependency effects, and conservative conflict checks.
- Added checkpoint labels, dependency snapshots, comparison, and restore controls.
- Added uninstall, disable, and untrack actions for managed non-core repositories, with ignored-path persistence to prevent unwanted rediscovery.
- Added a bulk **Repair tracked repos** recovery flow that rematerializes tracked state and can optionally synchronize dependencies.
- Added a dismissible notice when dependency synchronization is deferred during stack editing.

### Changed

- Reduced startup Git work by reusing discovered repo status instead of immediately scanning every repository twice.
- Treat untracked runtime and user payload files separately from tracked modifications in managed-repo status and the UI.
- Made Abort-strategy updates collision-aware: unrelated untracked files remain untouched, while incoming paths that would overwrite them are blocked.
- Existing tracked PR overlays now use their persisted metadata instead of requiring another GitHub API lookup.
- Same-repository GitHub PR URLs can be resolved and fetched locally before falling back to the GitHub API.
- Stack-edit actions defer broad dependency synchronization, while explicit updates and required frontend rebuild paths retain targeted synchronization.
- pnpm frontend installs use frozen-lockfile mode to avoid rewriting managed lockfiles.
- Release publishing can now be requested from a reviewed `main` commit; the workflow validates every version source and publishes the matching changelog section with the signed artifacts.

### Fixed

- Ignored untracked generated Python cache artifacts (`__pycache__`, `*.pyc`, and `*.pyo`) when determining whether a repository is dirty, without hiding tracked changes.
- Improved branch and detached-HEAD detection and normalized changed paths across platforms.
- Added post-operation cleanliness checks so materialization, rollback, and checkpoint restore cannot silently persist conflicted tracked state.
- Fixed tracked and same-repository PR overlay operations failing because of avoidable GitHub API rate-limit or authorization errors.
- Fixed frontend overlay synchronization and rebuild recovery when `pnpm-lock.yaml` is stale or has lockfile-only drift.
- Fixed transient Windows directory deletion failures during uninstall with retry and safe staging behavior.
- Fixed force-pushed pull requests failing to refresh cached PR overlay and preview refs with a non-fast-forward fetch rejection. Forced updates are restricted to disposable refs owned by ComfyUI Patcher.

[0.1.23]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.22...v0.1.23
[0.1.22]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.21...v0.1.22
[0.1.21]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.20...v0.1.21
[0.1.20]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.19...v0.1.20
[0.1.19]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.18...v0.1.19
[0.1.18]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.17...v0.1.18
[0.1.17]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.16...v0.1.17
[0.1.16]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.15...v0.1.16
[0.1.15]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.14...v0.1.15
[0.1.14]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.13...v0.1.14
[0.1.13]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.12...v0.1.13
[0.1.12]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.11...v0.1.12
[0.1.11]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.10...v0.1.11
[0.1.10]: https://github.com/xmarre/ComfyUI-Patcher/compare/v0.1.9...v0.1.10
