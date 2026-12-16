# The command line

This folder holds the Go code behind `fleet` and `fab`.

- [client](client) is the command line. `client/cmd/fleet` becomes `fleetc`, the one program behind `fleet` and `fab`. `client/cmd/fabc` talks to the Fab server. [PROTOCOL.md](client/PROTOCOL.md) describes the messages between the command line and the servers.
- `routes.json` and `routes-client.json`, at the root of the repository, say which command goes to which server.
- [fabclient](fabclient) and [cmd/fabclient](cmd/fabclient) are the part that sends Fab jobs.
- [staging](staging) holds defaults for a test installation.

Build it from the root of the repository. It needs Go 1.23 or later and no downloads:

```sh
sh scripts/build-kept-fleet go/client "$PWD/out/fleetc"
```

`scripts/stage-fleetd --client` does this for you during an install.

**To change the command line,** edit `client`, build it with the line above and run your change.

Code for the servers is in [rust](../rust).
