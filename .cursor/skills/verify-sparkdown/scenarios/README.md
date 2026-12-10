# Scenarios (owned by the PM)

journeys.json is the list of regressions SparkDown must keep fixed: one entry per past regression (RECHECK-049 items 1–26 to start). It names the RECHECK item, the title and the outcomes that must hold. scripts/journeys.py implements each entry. verify.py fails a run when an entry has no journey.

**Who edits this directory:** the PM (Sparky), or someone acting on the PM's written request. Changes go in a PR of their own that touches nothing outside this directory.

**How fix commits are kept out:**

1. **CI** ("Scenarios guard" in .github/workflows/scenarios-guard.yml) fails in two cases:
   - a pull request changes this directory together with any other path;
   - a pull request changes this directory without the scenarios label.

   On a push to main it fails when a single commit changes this directory together with other paths.

   The one exception is the commit that first adds this directory (there is no set before it to guard).
2. **Gate pin:** the box's release gate keeps the sha256 of this directory (verify.py --print-scenarios-hash) in its own script, outside this repo. Its verify-scenarios-pin step fails when the checkout's hash differs. A fix commit can't move the pin. When the PM approves a scenario change, the PM, or the maintainer acting on the PM's request, updates the pinned value.
3. **CODEOWNERS** lists this directory, so a scenario PR asks for the owner's review.

Adding a regression: add an entry here (in its own PR), then add the journey of the same id in scripts/journeys.py. Until the journey exists, the run fails for that entry, on purpose.
