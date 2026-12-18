# Hagency service discovery / 服务识别

`GET /hagency/api/v1/discovery` is public native-client metadata. It grants no session or device authority and returns `Cache-Control: no-store`. Send the exact public Host and omit browser Origin and Cookie headers. The server ignores `X-Forwarded-Host`.

原生客户端登录前须验证 `product == "hagency-server"` 和 `protocolVersion == 3`。Desktop 要求 `capabilities` 同时包含 `pasion-oauth`、`owner-agent-appservice-v1`、`global-agent-identity-v2`、`execution-device-v1` 和 `owner-direct-v1`。仅有 `serviceMxid` 不足以识别 Hagency 服务。`version` 表示服务端软件包版本。客户端还须验证 HTTPS 证书和 issuer。

新增字段 / Added fields:

```json
{
  "product": "hagency-server",
  "version": "0.1.0",
  "protocolVersion": 3,
  "capabilities": [
    "pasion-oauth",
    "owner-agent-appservice-v1",
    "projects-matrix-spaces-v1",
    "device-execution-v1",
    "execution-history-v1",
    "global-agent-identity-v2",
    "execution-device-v1",
    "owner-direct-v1",
    "agent-e2ee-device-v1",
    "processing-reaction-v1"
  ]
}
```

The response also includes `serverName`, `homeserver`, `serviceMxid`, `issuer`, `authorizationEndpoint`, `tokenEndpoint`, `registrationEndpoint` and `authorizationWindowMs`. Discovery reports the default authorization window of 30000 ms. Session responses report the granted window for clients that request a longer one. Check `homeserver` against the selected canonical origin and `issuer` against its `/auth/` URL. The Matrix OAuth metadata must agree. Ignore unknown optional capabilities and stop login on a missing required capability or unsupported protocol.

## Encrypted Agent delivery

`agent-e2ee-device-v1` identifies the personal Agent device protocol. Desktop checks for the separate `shared-agent-e2ee-v1` capability before creating an encrypted pool room. Discovery advertises it when the domain, transport and Matrix client are configured and all the [pool delivery switches](../config/examples/hagency.toml) are enabled. The same check applies to new crypto polls and device grants. The host still checks each assignment and room independently.

The device-authenticated `GET /hagency/api/v1/management/session` reports this host setting as `encryptedDeliveryEnabled`. Desktop combines it with the assignment’s `automaticDeliveryEnabled` flag for the Message responses screen. Older servers omit the setting. Treat a missing value as unknown. The v1 assignment readiness response keeps its existing fields.

本机开发 HTTPS 使用 `https://hagency.local`，对应 Matrix server name `hagency.local`。不能把旧 `localhost:8089` 部署的永久用户标识、Agent owner 和 AS namespace 原地改写为此身份：新开发域使用独立数据库及数据卷，旧部署完整保留。

Regression: PostgreSQL-backed real routing proves unauthenticated metadata retrieval, explicit product/version/capabilities, no issued credential/cookie, protected Projects still unauthorized, and mismatched Host rejection.

Protocol 3 assigns each new Agent to the current authenticated owner device. `executionDeviceId` is nullable for an unassigned identity; one device may execute several Agents. `PUT /hagency/api/v1/agents/{id}/execution-device` accepts only `expectedGeneration`, targets the authenticated device, and uses Agent generation as CAS. The removed execution-instance resource has no compatibility handler. Domain schema version 4 refuses earlier versions at startup; offline maintenance is explicit and backed up.

## Project registration for a federated Matrix Space

The Matrix room type remains `m.space` throughout project registration. “Agent Space” in Hagency means this Space has an active project registration.

A joined member can query `GET /hagency/api/v1/space-kind?room=<encoded-room-id>` on their own homeserver with Matrix authentication. The response contains a single boolean field, `agent`. The server checks local project registration first. For a Space created remotely it can also ask the creator's homeserver with a signed `GET /hagency/api/v1/federation/space-kind?room=<encoded-room-id>&viewer=<encoded-user-id>` request. Deployments with a separate federation listener must forward this Hagency path to the same backend. The responding server checks the requesting server's identity, the room ACL and the named member's current membership.

Use this result to display the Space type. Project identifiers and management operations remain scoped to the server that registered the project. Treat an unavailable or unsupported lookup as an unknown type. This lookup covers the local registry and the Space creator's registry.
