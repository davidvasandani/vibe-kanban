# Feature spec: idle PR monitor must not fork git per branch per tick
**What/why:** With no UI and no agent activity the coordinator spawns ~2,900 git processes/min re-deriving
unchanged remote resolutions. Resolutions must be reused until the inputs change; `git --version` must be probed once.
**Requirements:** FR1 cached resolution invalidated by git config / target ref / workspace set changes;
FR2 one config read per cold resolution; FR3 availability probe once per process; FR4 no behaviour change.
**Clarifications (self-resolved):** includes outside the config files and system config are not fingerprinted
(documented limitation; user-level configs are); Indeterminate results are never cached.
