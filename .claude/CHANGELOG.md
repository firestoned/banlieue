# Changelog

Engineering log, newest entry first. Every entry carries `**Author:**`.

Rolled over every 50 entries (`make changelog-rollover`): older entries are
in [`changelog/`](changelog/), one file per rollover, named by the date it was
rolled. The last rollover moved 634 entries to
[`2026-12-16.md`](changelog/2026-12-16.md).

## [2026-12-19 00:06] - Roadmap 28: macOS on EC2 Mac instances

**Author:** Erick Bourgeois

### Added
- `.github/community/28-ec2-mac.md`: a roadmap for macOS guests on the `ec2` class, with its rows in
  `ROADMAPS.md` and `.github/community/README.md`. Reserves ADR-0194.

### Changed
- `.github/community/24-ec2-provider.md`: the Dedicated Hosts exclusion points at roadmap 28.

### Why
AWS offers `mac2-m2.metal` in `ca-central-1`; Azure offers no macOS VM. Dedicated Hosts change capacity, power
and pool refill enough to need a decision before code.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-16 20:45] - chore(changelog): roll the engineering log over every 50 entries

**Author:** Erick Bourgeois

### Added
- `scripts/changelog-rollover.sh`, `make changelog-rollover`: once `.claude/CHANGELOG.md` holds 50 entries (`CHANGELOG_ROLLOVER_ENTRIES`), it moves, unchanged, to `.claude/changelog/<YYYY-MM-DD>.md`, named by the day of the rollover (`-2` and up for a second one that day, never overwriting), and a new log starts with a link to it. Below the limit it does nothing; `--force` rolls over at any count; a log with no entries is never archived.
- `scripts/changelog-rollover-test.sh`, `make changelog-rollover-test`: 11 cases in a throwaway directory (below and at the limit, archive byte-identical, same-day suffix, `--force`, empty log, refused limit, date, flag and missing file).
- `.claude/changelog/2026-12-16.md`: the first rollover, all 634 entries from 2026-05-24 to 2026-12-16 (27,106 lines), byte-identical to the log on main at `d5fc049a`.

### Changed
- `.claude/rules/documentation.md`, `.claude/SKILL.md` (`update-changelog`): run `make changelog-rollover` before adding an entry; archives are never edited afterwards; past roadmap numbers stay as written in the archives too.

### Why
The log had reached 27,106 lines (1.5 MB), too large to open or read in one pass. Rolling over every 50 entries keeps the current log short, and dated archives keep every entry.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only (plus a script and two Makefile targets)
