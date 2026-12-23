---
xolotl: patch
---

The export spool now frees space as soon as its last reference to a delivered request is removed. This fixes cases where files were gone but still counted toward the spool limit.
