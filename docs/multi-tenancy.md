# Multi-Tenant DICOM Services

This guide covers two distinct project-routing models: static AE-title routing for `StoreScp` ingestion and authenticated project-prefixed retrieval through WADO-RS. StoreSCP routing is not, by itself, an authentication or authorization boundary between tenants; WADO-RS uses JWT authorization and a project-scoped manifest.

For individual API options, see the [StoreScp guide](./storescp.md), [MoveScu guide](./movescu.md), and [WADO-RS guide](./wado-rs.md).

## Routing Model

The route depends on the DICOM operation:

| Operation | Project route key | Sender check |
|-----------|-------------------|--------------|
| Direct C-STORE push | Called AE Title in `projectAeRoutes` | Optional per-route `allowedCallingAeTitles` |
| C-MOVE C-STORE sub-operation | Move Originator AE Title in `projectMoveAeRoutes` | PACS Calling AE checked by `moveCallingAeTitles`; optional per-route allowlist |

These are separate options because the project key arrives in a different part of each DICOM exchange. A direct sender selects a project by connecting to that project's Called AE. For C-MOVE, every project uses the same destination AE; the PACS opens the C-STORE association to the shared StoreSCP AE and carries the originating MoveSCU AE in the C-STORE command instead.

For C-MOVE, three AE roles must not be confused:

- `MoveScu.callingAeTitle` identifies the MoveSCU to the PACS. The PACS is expected to return this value as the Move Originator AE Title (0000,1030) on each C-STORE sub-operation.
- `MoveScu.calledAeTitle` identifies the remote PACS that receives the C-MOVE request.
- `moveDestination` is the Called AE Title the PACS uses for its C-STORE sub-associations. For a shared receiver, this is the StoreSCP's global `calledAeTitle`, and is the same for every project.

The incoming C-STORE Calling AE is the PACS sender, not the MoveSCU. It is checked separately using `moveCallingAeTitles`.

For example, the C-MOVE request goes from `PORTAL_PRJ_A` to `HOSPITAL_PACS` and names `CURATION_SCP` as its Move Destination. The subsequent C-STORE sub-association is from `HOSPITAL_PACS` to `CURATION_SCP`, with `PORTAL_PRJ_A` carried as the Move Originator AE Title:

```text
C-MOVE request:  Calling AE=PORTAL_PRJ_A  -> Called AE=HOSPITAL_PACS
                 Move Destination=CURATION_SCP
C-STORE request: Calling AE=HOSPITAL_PACS -> Called AE=CURATION_SCP
                 Move Originator AE=PORTAL_PRJ_A
```

Therefore, `projectAeRoutes` cannot simply be reused as-is for C-MOVE: its `calledAeTitle` matches the association destination, which is shared for all C-MOVE projects. `projectMoveAeRoutes` instead matches the Move Originator AE Title. A single generic route list could represent both only if every route explicitly identified which DICOM field it matches; keeping two options makes that distinction visible in configuration. `moveCallingAeTitles` remains a separate sender allowlist for the PACS itself.

### Message Flow

The two routing paths look like this. A direct sender selects the project using the Called AE Title. For C-MOVE, the PACS connects to the shared StoreSCP AE and the Move Originator AE Title selects the project for each stored instance.

```mermaid
sequenceDiagram
  autonumber
  participant Direct as Direct sender
  participant Move as MoveScu
  participant PACS
  participant SCP as StoreScp
  participant Routes as Static routes
  participant Storage as Project storage

  alt Direct C-STORE push
    Direct->>SCP: C-STORE (Called AE=CURATION_PRJ_A)
    SCP->>Routes: Match Called AE in projectAeRoutes
    Routes-->>SCP: project-a
    SCP->>Storage: Store instance in project-a
    Storage-->>SCP: Stored
    SCP-->>Direct: C-STORE-RSP success
  else C-MOVE sub-operations
    Move->>PACS: C-MOVE-RQ (Calling AE=PORTAL_PRJ_A, Move Destination=CURATION_SCP)
    PACS->>SCP: C-STORE association (Calling AE=HOSPITAL_PACS, Called AE=CURATION_SCP)
    SCP->>Routes: Check HOSPITAL_PACS in moveCallingAeTitles
    Routes-->>SCP: Allowed
    loop Each C-MOVE sub-operation
      PACS->>SCP: C-STORE-RQ (Move Originator AE=PORTAL_PRJ_A)
      SCP->>Routes: Match originator AE in projectMoveAeRoutes
      Routes-->>SCP: project-a
      SCP->>Storage: Store instance in project-a
      Storage-->>SCP: Stored
      SCP-->>PACS: C-STORE-RSP success
      PACS-->>Move: C-MOVE-RSP pending
    end
    PACS-->>Move: Final C-MOVE-RSP
  end
```

## Configuration

The following example uses filesystem storage. Each project's `outDir` is explicit so that storage separation is visible:

```typescript
import { MoveScu, StoreScp } from '@nuxthealth/node-dicom';

const receiver = new StoreScp({
  port: 11112,
  calledAeTitle: 'CURATION_SCP',
  moveCallingAeTitles: ['HOSPITAL_PACS'],
  projectStorages: [
    {
      projectId: 'project-a',
      storageBackend: 'Filesystem',
      outDir: './dicom-storage/project-a'
    },
    {
      projectId: 'project-b',
      storageBackend: 'Filesystem',
      outDir: './dicom-storage/project-b'
    }
  ],
  projectAeRoutes: [
    {
      calledAeTitle: 'CURATION_PRJ_A',
      projectId: 'project-a',
      allowedCallingAeTitles: ['IMPORT_A']
    },
    {
      calledAeTitle: 'CURATION_PRJ_B',
      projectId: 'project-b',
      allowedCallingAeTitles: ['IMPORT_B']
    }
  ],
  projectMoveAeRoutes: [
    { moveOriginatorAeTitle: 'PORTAL_PRJ_A', projectId: 'project-a' },
    { moveOriginatorAeTitle: 'PORTAL_PRJ_B', projectId: 'project-b' }
  ]
});

receiver.start();

const projectAMoveScu = new MoveScu({
  addr: 'pacs.hospital.org:104',
  callingAeTitle: 'PORTAL_PRJ_A',
  calledAeTitle: 'HOSPITAL_PACS'
});

const result = await projectAMoveScu.moveStudy({
  query: {
    StudyInstanceUID: '1.2.3.4.5',
    QueryRetrieveLevel: 'STUDY'
  },
  moveDestination: 'CURATION_SCP',
  queryModel: 'StudyRoot'
});
```

For project B, use a `MoveScu` with `callingAeTitle: 'PORTAL_PRJ_B'`. The PACS still sends its C-STORE sub-operations to `CURATION_SCP`; the Move Originator AE Title selects the project route.

## PACS Requirements

Configure the PACS to:

1. Recognize `CURATION_SCP` as the C-MOVE destination at the receiver's address and port.
2. Accept each project-specific MoveSCU Calling AE, such as `PORTAL_PRJ_A` and `PORTAL_PRJ_B`, when sending C-MOVE requests.
3. Preserve the Move Originator AE Title on each C-STORE sub-operation. The StoreSCP uses it to select the project.
4. Send C-STORE associations from a Calling AE allowed by `moveCallingAeTitles`, such as `HOSPITAL_PACS`.

The Move Originator Message ID is required for a C-MOVE sub-operation and is available as event metadata, but it does not select a project. No in-memory job registry, shared process state, or routing affinity is required.

## Routing and Failure Behavior

- Direct pushes are routed by their project-specific Called AE Title. C-MOVE sub-operations are routed by the Move Originator AE Title.
- When `projectStorages` is configured, every route must refer to a configured `projectId`.
- Unknown routes, missing required C-MOVE originator fields, or disallowed sender AEs are rejected. There is no default-project fallback.
- Project IDs are server configuration, restricted to ASCII letters, digits, hyphens, and underscores. They are also used as storage-key prefixes where applicable.
- Route configuration is static for each StoreSCP instance. Update the configuration and restart/redeploy instances to change project mappings.

## Multiple Instances and Storage

The same static route configuration can be deployed to multiple StoreSCP replicas. They can accept sub-operations without depending on which process handled the original C-MOVE request. This removes a need for process affinity, but does not make local disks shared: use shared storage or S3-compatible storage if data must be visible across replicas.

Use separate project directories, buckets, or other storage boundaries appropriate to your deployment. `projectId` routing prevents accidental assignment to a default project; it does not enforce storage IAM policies or tenant authorization.

## Security Boundaries

AE Titles are routing identifiers, not cryptographic identities. Calling AE allowlists and optional source-IP checks reduce accidental or unauthorized routing, but do not replace network controls or authenticated transport. Keep the DICOM listener on a trusted network and apply firewall rules. This API does not configure DICOM TLS.

If the PACS cannot preserve the Move Originator AE Title, the shared C-MOVE route cannot reliably distinguish projects. Do not route those transfers to a default project; configure distinct receiver destinations or another server-side separation mechanism instead.

## WADO-RS Multi-Tenancy

WADO-RS uses a different tenant boundary from StoreSCP. A client selects the project in the URL, and a signed bearer token must authorize that same project. The WADO server then resolves DICOM UIDs only within that project's manifest. Project IDs can be aligned with the IDs used by StoreSCP, but the routing configuration and manifest are separate: storing an instance through StoreSCP does not automatically add it to the WADO manifest.

| Concern | StoreSCP ingestion | WADO-RS retrieval |
|---------|--------------------|-------------------|
| Project selection | Called AE Title or Move Originator AE Title | `projectId` in `/wado/{projectId}/...` |
| Access control | Static routes and optional AE allowlists | Signed JWT claims; optional required scope |
| Project data mapping | `projectStorages` | Project-scoped manifest entries mapped to named S3 storage |

### Configure the WADO Server

Authenticated WADO mode requires S3 storage definitions, a manifest adapter, and JWT validation configuration. Every manifest entry must include its `projectId`, `storageId`, object key, and a non-empty S3 `versionId`. The project ID in the manifest is the tenant namespace; the same study, series, or instance UID may exist in another project's manifest without resolving to that project's object.

```typescript
import {
  WadoJwtAlgorithm,
  WadoManifestAdapter,
  WadoServer,
  WadoStorageType
} from 'node-dicom-rs';

const wado = new WadoServer(8043, {
  storageType: WadoStorageType.S3,
  manifest: {
    adapter: WadoManifestAdapter.Sqlite,
    sqlitePath: './data/wado-manifest.sqlite'
  },
  s3Storages: [
    {
      storageId: 'project-a-store',
      config: {
        bucket: 'project-a-dicom',
        endpoint: 'https://s3.example.org',
        accessKey: process.env.PROJECT_A_S3_ACCESS_KEY!,
        secretKey: process.env.PROJECT_A_S3_SECRET_KEY!
      }
    },
    {
      storageId: 'project-b-store',
      config: {
        bucket: 'project-b-dicom',
        endpoint: 'https://s3.example.org',
        accessKey: process.env.PROJECT_B_S3_ACCESS_KEY!,
        secretKey: process.env.PROJECT_B_S3_SECRET_KEY!
      }
    }
  ],
  auth: {
    jwksUrl: 'https://identity.example.org/.well-known/jwks.json',
    issuer: 'https://identity.example.org/',
    audience: 'dicom-wado',
    projectClaim: 'projects',
    tokenTypeClaim: 'token_use',
    tokenTypeValue: 'access',
    scopeClaim: 'scope',
    requiredScope: 'dicom.read',
    allowedAlgorithms: [WadoJwtAlgorithm.RS256]
  }
});

await wado.ingestManifest([
  {
    projectId: 'project-a',
    studyInstanceUid: '1.2.3',
    seriesInstanceUid: '1.2.3.4',
    sopInstanceUid: '1.2.3.4.5',
    object: {
      storageId: 'project-a-store',
      objectKey: 'opaque/object-a',
      versionId: 'exact-s3-version'
    }
  },
  {
    projectId: 'project-b',
    studyInstanceUid: '1.2.3',
    seriesInstanceUid: '1.2.3.4',
    sopInstanceUid: '1.2.3.4.5',
    object: {
      storageId: 'project-b-store',
      objectKey: 'opaque/object-b',
      versionId: 'another-exact-s3-version'
    }
  }
]);

wado.start();
```

In this example, both projects contain the same DICOM UIDs, but their manifest rows resolve to different storage entries. In production, keep S3 credentials, bucket names, object keys, and version IDs server-side. The JWT project claim may be a project ID or an array of project IDs; when `requiredScope` is configured, the token must also contain that scope. Project IDs in WADO paths are limited to ASCII letters, digits, dot, underscore, and hyphen.

### Client Request and Authorization

The viewer sends the access token to WADO and uses the selected project in the URL:

```bash
curl \
  -H "Authorization: Bearer $ACCESS_TOKEN" \
  -H 'Accept: application/dicom+json' \
  'https://dicom.example.org/wado/project-a/studies/1.2.3/series/1.2.3.4/instances/1.2.3.4.5/metadata'
```

The token must have a valid signature, issuer, audience, expiration, and configured token-type claim. WADO returns `401` for a missing or invalid token, `403` when a valid token does not authorize the URL project or required scope, and `404` when the project or requested resource is unavailable. JWKS refresh failures fail closed with `503`. Do not trust the URL project ID alone, and do not accept project selection from arbitrary headers, query parameters, or DICOM UIDs.

### Project Controls and Deployment

`WadoServer.getProjectManifestMetrics(projectId)` reports that project's manifest counts and enabled/readiness state. `setProjectEnabled(projectId, enabled)` controls whether new requests for the project are accepted; disabling it returns `404` for new requests and does not interrupt requests or streams already in progress. `getHealthStatus()` reports process liveness and service readiness. These are native `WadoServer` APIs, not HTTP endpoints. Project enablement is in-process state and must be restored by the application after a restart.

For deployment, forward the original `/wado/{projectId}/...` path and `Authorization` header through the reverse proxy to a private WADO listener. Terminate TLS at the proxy, keep the listener on a trusted network, and configure explicit CORS origins for browser clients. Use PostgreSQL when WADO hosts need to share a manifest catalog. SQLite persists a local catalog across restarts; the Memory adapter is local to one process. See the [WADO-RS guide](./wado-rs.md) for all endpoints, configuration options, and response behavior.