# Velterm

Velterm is a terminal multiplexer and session manager for AI coding agents and interactive shells, supporting multi-machine federation and remote monitoring.

## Language

### Mesh & Federation

**Node**:
A running `veltermd` instance on a machine, including the local machine itself.
_Avoid_: Host, remote host, server, box

**Peer**:
Another trusted **Node** federated symmetrically with the local **Node** to share **Sessions** and media.
_Avoid_: Remote host, worker, slave

**Client**:
A trusted inbound-only thin client, such as the iOS `veltermapp`, that connects to a **Node** to observe or drive **Sessions** without hosting PTYs of its own.
_Avoid_: Remote host, gateway client

**Cluster**:
A single-owner set of **Nodes** and **Clients** that share a **Cluster Key** for blinded discovery.
_Avoid_: Fleet, workspace group, tailnet

**Cluster Key**:
A client-side secret shared across a **Cluster** to gate local discovery beacons and encrypt endpoint records; it never authorizes a connection on its own and is never sent to a **Relay**.
_Avoid_: Shared password, API key, relay key

**Node Identity**:
The persistent cryptographic identity of a **Node** or **Client**, pinned explicitly by each **Peer** that trusts it.
_Avoid_: Host ID, machine ID

**Relay**:
A zero-trust public peering server (`velterm-peer`) that provides ephemeral pairing mailboxes, an encrypted endpoint directory, and a blind fallback tunnel when direct **Peer** connectivity is blocked.
_Avoid_: Proxy, hub, coordinator, gateway

**Relay Token**:
An optional admission secret presented to a **Relay** to prevent unauthorized bandwidth use, kept strictly separate from the **Cluster Key**.
_Avoid_: Cluster key, auth token

### Sessions & Workspace

**Session**:
A managed PTY process owned by a single **Node**, tracked with status, scrollback, and cached media.
_Avoid_: Tab, pane, terminal

**Group**:
A named folder of **Sessions** organized in the workspace sidebar.
_Avoid_: Project, workspace, tag
