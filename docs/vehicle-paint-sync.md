# Vehicle paint and fitted parts

The [original investigation](history/vehicle-paint-sync.md) describes a local trial.
Its claim that no paint travels between clients no longer holds.

- [Client messages](../crates/larp-net/src/client.rs) include both `vehicle_paint` and `vehicle_looks`. The [network tests](../crates/larp-net/src/lib.rs) cover relaying paint and replaying appearance to a late joiner.
- [Vehicle looks](../mods/sixm/src/vehicle_looks.rs) checks incoming parts against the local catalog. Its `copy_writable` check requires an empty vehicle and a speed reading from 0 up to, but not including, 0.15. A car version (a preset) waits for the same: it changes the kit.
- [Paint handling](../mods/sixm/src/vehicle_paint.rs) covers the older paint message. A fitted item is not a measurement of rendered colour.
