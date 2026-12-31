# Exceptional mod API retirement: proposal

This proposal is for council review. It changes no policy or authority and does not approve any
retirement. The [published SDK promise](direction.md#what-is-published-stays) remains in force:
published parts go only when keeping them would be wrong or unsafe, or when the vanilla code they
stood for is gone. A deprecation window or date alone never permits removal.

Guidance can recommend an alternative to new authors while the old API stays supported. Formal
[deprecation](lifecycle.md#moving-a-feature-to-a-mod) also needs a concrete replacement and tests;
it keeps the old path working. If no replacement exists, offer guidance where useful and identify
a concrete migration authors can own if possible. Horizon need not build a replacement for a
feature mod authors can own. Until there is a concrete migration, leave the item protected rather
than marking it deprecated.

For an exceptional retirement, the proposed review record should cover:

- **Scope and reason:** name each published ID and Wasm call, its behavior and why the published
  exception applies. Compare the authenticated SDK registry baseline with the candidate catalog
  and exports; list affected consumers found, how they were found, and unknown or undiscoverable
  consumers. A missing registry entry or an empty search is not proof of no use.
- **Migration and notice:** describe the replacement or author-owned migration, what breaks and
  how each known consumer can move. Notify consumer owners and record responses and unresolved
  impacts. If no concrete migration is possible, keep the item protected.
- **Compatibility and recovery:** test old and migrated consumers, mixed versions and dependencies,
  and save/load behavior. Explain refusal of incompatible combinations, world backup and recovery,
  and how to return to the last known working build without overwriting the only world copy.
- **Decision and implementation:** obtain the applicable individual design and governance approvals,
  with human review of the evidence and unresolved risks; record the decisions and last known working
  build. A separate reviewed change must update the lifecycle and surface checks, references and
  release notes for the exact approved scope. Follow [governance](../../../GOVERNANCE.md); this
  checklist does not substitute for its decisions or permit a blanket approval.
