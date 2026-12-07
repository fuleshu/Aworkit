<!-- adashi:architecture:begin -->
<!-- adashi:generated revision=677080647785651 -->
# Architecture — `crates/aworkit-local-store/src/residents` (generated)
Generated from the Adashi design model; do not edit, change the model.
These responsibilities are already owned here: extend them, do not duplicate.

- **Resident Operational Store** (Component) — Responsibilities: Persists the operational facts that let a Chat behave as a Resident: its…

Boundaries crossing this folder:
- Telegram Delivery & Resident Gateway -> Resident Operational Store: Admits an inbound Telegram message through the one Resident queue admission and persists d…

Bound here:

Markdown design specifications:


- [Resident daily budget implementation: pricing, cursor accrual and the dispatch g…](../../../../docs/adashi/design-bd5900bcfe1b3ae1707f21b32db35c91cb04c3d022025fe329180c41abc81a41.md)
5 more Markdown design(s); see the root index.
<!-- adashi:architecture:end -->
