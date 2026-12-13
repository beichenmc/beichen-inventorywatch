# Changelog

## 0.1.3 - 2026-12-12

### Fixed
- Retain failed `/invgive` / `/endergive` overflow queue appends in the in-memory requeue buffer so items are retried on next join rather than dropped.
- Check `set_offline_storage` return status in `/invclear` / `/enderclear` instead of reporting success on disk write failure, and skip writes when zero items matched.
- Guard mirror GUI slot updates in `resync_moved`, `switch_to_live`, `switch_to_offline`, and `rebase_offline` with `gui_context::current_instance` so stale updates cannot write into a replacement menu.
- Fix `/endergive` and `/enderclear` usage messages and reject non-positive or non-numeric `[amount]` arguments in `/invgive` / `/endergive`.
