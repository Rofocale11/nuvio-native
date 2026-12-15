# Seedpipe patch

Source pinned to librqbit-dualstack-sockets 0.7.0 from crates.io.

`BindDevice::bind_sref` called socket2's `bind_device` (SO_BINDTODEVICE) on
every Unix but macOS, and socket2 has it only on Linux, Android and Fuchsia,
so the crate did not compile for FreeBSD and the other BSDs. The patch limits
that path to those three systems; elsewhere (Windows, the BSDs) binding to an
interface returns `Error::BindDeviceNotSupported`, as it already did on
Windows. Nothing else changes.
It also renames an unused parameter on Windows (`_name`), which warned once the crate became a path dependency.
