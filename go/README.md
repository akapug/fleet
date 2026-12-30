# The command line

This folder holds the Go code behind `fleet` and `fab`.

- [client](client) is the command line. `client/cmd/fleet` becomes `fleetc`, the one program behind `fleet` and `fab`. `client/cmd/fabclient` sends Fab jobs, and `client/cmd/fabc` asks the Fab server the rest. [PROTOCOL.md](client/PROTOCOL.md) describes the messages between the command line and the servers.
- `kept-client/routes.json` says which command goes to which server. Staging makes the small copy an installed client reads.
- [staging](staging) holds defaults for a test installation.

Build it from the root of the repository. It needs Go 1.23 or later and no downloads:

```sh
( out="$PWD/out" && cd go/client && go build -o "$out/fleetc" ./cmd/fleet )
```

`scripts/stage-fleetd --client` does this for you during an install.

**To change the command line,** edit `client`, build it with the line above and run your change.

Code for the servers is in [rust](../rust).
