# venus-rust-libs

Rust libraries for [Venus OS](https://github.com/victronenergy/venus/wiki):

- [velib](./velib): Venus OS D-Bus services through the item API
  (`com.victronenergy.BusItem`).
  See the [D-Bus API](https://github.com/victronenergy/venus/wiki/dbus-api).
- [evcharger](./evcharger): the `com.victronenergy.evcharger` service, its
  [paths](https://github.com/victronenergy/venus/wiki/dbus#evcharger), texts and
  controls, for the services that offer it and the programs that use it; with
  the feature `s2`, its S2 resource manager on s2-evse.
- [s2-evse](./s2-evse): an [S2](https://docs.s2standard.org) resource manager
  for an EVSE, without I/O. A transport, such as the
  [Venus OS D-Bus S2 interface](https://github.com/victronenergy/venus/wiki/Venus-OS-D%E2%80%90Bus-S2-Interface)
  that velib provides, carries the messages.

## License

MIT, per crate: [velib](./velib/LICENSE), [evcharger](./evcharger/LICENSE),
[s2-evse](./s2-evse/LICENSE).
