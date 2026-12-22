# WADO-RS Server

WADO-RS (Web Access to DICOM Objects - RESTful Services) is a DICOMweb service for retrieving DICOM studies, series, instances, frames, and metadata over HTTP. This implementation follows the [DICOM Part 18](http://dicom.nema.org/medical/dicom/current/output/html/part18.html) specification.

## Overview

The WADO-RS server provides RESTful HTTP endpoints for retrieving DICOM objects and metadata. It supports:

- Multiple storage backends (Filesystem, S3)
- Multiple storage backends (Filesystem, S3)
- Content negotiation (DICOM, DICOM JSON)
- Pixel data transcoding
- Frame-level retrieval
- Metadata-only retrieval
- CORS support
- Configurable feature flags

Metadata endpoints return DICOM JSON with full eight-digit group/element tag
keys, separate values for multi-valued attributes, numeric values and nested
sequences. Pixel Data, Float Pixel Data and Double Float Pixel Data are omitted;
retrieve pixel data through the frame or instance endpoints instead.

## Configuration

```typescript
const config = {
    storageType: 'Filesystem' | 'S3',
    
    // Storage backend configuration
    basePath?: string,              // Required for Filesystem
    s3Config?: S3Config,           // Required for S3
    s3Storages?: WadoS3Storage[],  // Named stores for manifest mode
    manifest?: {                   // Defaults based on s3Storages when omitted
        adapter: 'Memory' | 'Sqlite' | 'Postgres' | 'None',
        sqlitePath?: string,       // Required for Sqlite
        postgresUrl?: string       // Required for Postgres
    },
    auth?: {                       // Enables project routes and JWT validation
        jwksUrl: string,           // HTTPS JWKS endpoint; keys are cached
        issuer: string,
        audience: string,
        tokenTypeClaim: string,
        tokenTypeValue: string,
        projectClaim?: string,     // Defaults to "projects"
        scopeClaim?: string,
        requiredScope?: string,
        allowedAlgorithms?: WadoJwtAlgorithm[], // Defaults to ["RS256"]
        jwksCacheSeconds?: number, // Defaults to 300
        jwksTimeoutSeconds?: number, // Defaults to 5
        clockSkewSeconds?: number // Defaults to 30
    },
    bindAddress?: string,          // IP address (default: 0.0.0.0)
    
    // Feature toggles
    enableMetadata?: boolean,      // Enable metadata endpoints (default: true)
    enableFrames?: boolean,        // Enable frame retrieval (default: true)
    enableRendered?: boolean,      // Enable rendered endpoints (default: false)
    enableThumbnail?: boolean,     // Enable thumbnail generation (default: false)
    enableBulkdata?: boolean,      // Enable bulkdata retrieval (default: false)
    
    // Transcoding options
    defaultTranscoding?: 'None' | 'JpegBaseline' | 'Jpeg2000' | 'Png' | 'Uncompressed',
    
    verbose: true
};

const server = new WadoServer(8043, config);
server.start();
```

### Manifest-Resolved, Version-Pinned S3 Storage

Use `s3Storages` and `ingestManifest()` to resolve standard DICOM UIDs to opaque S3 keys and optional exact object versions. `manifest.adapter` selects the resolver index: `Memory` keeps it in process memory, `Sqlite` stores it in a local database, `Postgres` stores it in PostgreSQL, and `None` disables the resolver and preserves legacy UID-derived behavior. For backward compatibility, a non-empty `s3Storages` defaults to `Memory`; without it, the adapter defaults to `None`. Resolver mode does not fall back to UID-derived keys when an entry is missing or a version cannot be read.

```typescript
import { WadoManifestAdapter, WadoServer, WadoStorageType } from 'node-dicom-rs';

const wado = new WadoServer(8043, {
    storageType: WadoStorageType.S3,
    manifest: {
        adapter: WadoManifestAdapter.Sqlite,
        sqlitePath: '/var/lib/node-dicom/wado-manifest.sqlite'
    },
    bindAddress: '127.0.0.1',
    s3Storages: [
        {
            storageId: 'project-a',
            config: {
                bucket: 'private-dicom-a',
                endpoint: 'https://s3.example.internal',
                accessKey: process.env.S3_ACCESS_KEY!,
                secretKey: process.env.S3_SECRET_KEY!
            }
        }
    ],
    enableMetadata: true,
    enableFrames: true,
    enableRendered: true,
    enableThumbnail: true,
    enableBulkdata: true
});

await wado.ingestManifest([
    {
        studyInstanceUid: '1.2.3',
        seriesInstanceUid: '1.2.3.4',
        sopInstanceUid: '1.2.3.4.5',
        object: {
            storageId: 'project-a',
            objectKey: 'records/opaque-object-9482',
            versionId: '3Lg...exact-version'
        }
    }
]);

wado.start();
```

Call `ingestManifest()` with one or more batches before `start()`. Each batch upserts its entries. Existing persistent catalog entries are retained unless replaced explicitly. In legacy single-scope mode, `{ replaceAll: true }` replaces the complete catalog. In tenant mode, `{ replaceAll: true, projectId: 'project-a' }` replaces only that project's entries; replacement batches must contain entries for that project only, and an empty batch clears its manifest. After the server starts, ingestion supports incremental upserts only. SQLite creates its database and schema automatically; PostgreSQL requires a connection URL. Duplicate study/series/instance UID tuples within a batch and unregistered `storageId` values are rejected. A failed batch is not partially applied.

Call `getManifestMetrics()` between batches to inspect the current catalog and import state:

```typescript
const metrics = await wado.getManifestMetrics();
console.log(metrics.studyCount, metrics.seriesCount, metrics.instanceCount);

const projectMetrics = await wado.getProjectManifestMetrics('project-a');
console.log(projectMetrics.studyCount, projectMetrics.seriesCount, projectMetrics.instanceCount);

// Stop new requests for a project without stopping the shared WADO listener.
wado.setProjectEnabled('project-a', false);

const health = wado.getHealthStatus();
console.log(health.live, health.ready);
```

The returned counts reflect the current catalog after successful ingests, not the cumulative number of rows sent; `ingestBatchCount` counts successful calls. `manifestLoaded` becomes true after the first successful batch, and `started` becomes true after the server starts. The call waits for an active ingest to finish so all values describe a consistent snapshot.

`getProjectManifestMetrics(projectId)` returns counts scoped to that project and its `enabled`/`ready` state. Projects are enabled by default; project readiness additionally requires the server to be ready and at least one instance in that project's manifest. Disabling a project immediately rejects new requests with `404`, and re-enabling it restores access. Existing requests and response streams are not interrupted. `getHealthStatus()` reports process liveness and service readiness; readiness requires a loaded manifest and a successfully bound listener. These are `WadoServer` APIs, not HTTP endpoints. Project enablement is process-local and must be restored after a restart. Per-project batch history is not tracked.

Study, series, and their metadata endpoints enumerate only matching entries in the selected project's manifest. DICOM UIDs are resolved within that project, so the same UID may exist in more than one project without sharing its manifest entry. Instance, metadata, frame, bulkdata, rendered, and thumbnail endpoints use the resolved object reference. Set `versionId` to pin an object; when omitted, the current object version is requested. An unavailable pinned version returns an error and is never retried without the version.

### Multi-Tenant Access and Authorization

Set `auth` to enable project-prefixed paths and local JWT validation. Auth mode requires S3 `s3Storages`, a manifest adapter, a valid `projectId` on every manifest row, and a non-empty S3 `versionId`. Existing unscoped paths are not served in this mode. The URL prefix is `/wado/{projectId}/studies/{studyUid}/...`; project IDs are limited to ASCII letters, digits, dot, underscore, and hyphen. Every request is resolved only against the manifest entries for the project in its URL. The JWT must have a valid signature, `iss`, `aud`, and `exp`; `nbf` is validated when present. Its configured token-type claim must match, and its project claim must contain the URL project ID as either a string or an array of strings. Optional scope validation accepts a whitespace-delimited string or string array. Missing/invalid tokens return `401`, valid tokens without the project or required scope return `403`, and missing DICOM resources return `404`.

The service loads JWKS at startup and caches keys for `jwksCacheSeconds` (default 300). A previously unseen `kid` can trigger a refresh, limited to once every five seconds per server instance; individual WADO requests otherwise verify JWTs locally and do not call the identity provider. `jwksUrl` must use HTTPS. The default allowlist is `RS256`; supported asymmetric algorithms are configurable. JWKS refresh failures fail closed with `503`, and a failed initial JWKS load prevents the server from starting.

```typescript
import { WadoJwtAlgorithm, WadoManifestAdapter, WadoServer, WadoStorageType } from 'node-dicom-rs';

const wado = new WadoServer(8043, {
    storageType: WadoStorageType.S3,
    manifest: {
        adapter: WadoManifestAdapter.Postgres,
        postgresUrl: process.env.WADO_MANIFEST_DATABASE_URL!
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
        allowedAlgorithms: [WadoJwtAlgorithm.RS256],
        jwksCacheSeconds: 300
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
    }
]);
wado.start();
```

The viewer sends the bearer token directly to WADO. Caddy or Traefik should forward the original path and `Authorization` header to the private WADO listener; Nuxt/Nitro must not proxy DICOM responses. For example, Caddy's `reverse_proxy 127.0.0.1:8043` preserves the `/wado/{projectId}/...` path. Terminate TLS at the proxy, keep the WADO listener private, and set explicit `corsAllowedOrigins` if browser access is cross-origin. Authenticated WADO rejects wildcard CORS origins.

Project IDs in URL paths are not authorization by themselves. Do not select a project from query parameters, arbitrary headers, S3 details, or DICOM UIDs. Keep S3 credentials, bucket names, object keys, and version IDs server-side.

The client-facing WADO-RS URLs and media negotiation remain standard. Storage IDs, bucket details, credentials, object keys, and version IDs are server-side metadata and are not returned in WADO responses.

### S3 Storage

Uses S3-compatible object storage (AWS S3, MinIO, etc.):

```javascript
const config = {
    storageType: 'S3',
    s3Config: {
        endpoint: 'https://s3.amazonaws.com',
        region: 'us-east-1',
        bucket: 'my-dicom-bucket',
        accessKeyId: 'YOUR_ACCESS_KEY',
        secretAccessKey: 'YOUR_SECRET_KEY'
    },
    verbose: true
};

const server = new WadoServer(8043, config);
server.start();
```

## DICOM Part 18 Endpoints

### Retrieve Study

Retrieve all instances in a study:

```
GET /studies/{studyUID}
Accept: application/dicom
```

Returns multipart/related response with all DICOM instances.

**Status:** ✅ Implemented (Filesystem & S3)

### Retrieve Series

Retrieve all instances in a series:

```
GET /studies/{studyUID}/series/{seriesUID}
Accept: application/dicom
```

Returns multipart/related response with all DICOM instances in the series.

**Status:** ✅ Implemented (Filesystem & S3)

### Retrieve Instance

Retrieve a single DICOM instance:

```
GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}
Accept: application/dicom
```

**Status:** ✅ Implemented

**Example:**

```javascript
const response = await fetch(
    'http://localhost:8043/studies/1.2.3/series/4.5.6/instances/7.8.9',
    { headers: { 'Accept': 'application/dicom' } }
);

const dicomBuffer = await response.arrayBuffer();
fs.writeFileSync('retrieved.dcm', Buffer.from(dicomBuffer));
```

### Retrieve Instance Metadata

Retrieve metadata for a specific instance as DICOM JSON:

```
GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}/metadata
```

Returns DICOM JSON array with one element (the instance metadata).

**Status:** ✅ Implemented

**Example:**

```javascript
const response = await fetch(
    'http://localhost:8043/studies/1.2.3/series/4.5.6/instances/7.8.9/metadata'
);

const metadata = await response.json();
console.log(metadata[0]['0020000D']); // Study Instance UID
```

### Retrieve Study/Series Metadata

Retrieve metadata for all instances in a study or series:

```
GET /studies/{studyUID}/metadata
GET /studies/{studyUID}/series/{seriesUID}/metadata
```

Returns DICOM JSON array with metadata for all instances.

**Status:** Implemented

### Retrieve Frames

Retrieve specific frames from a multi-frame instance:

```
GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}/frames/{frameList}
Accept: application/octet-stream
```

Frame list can be:
- Single frame: `1`
- Multiple frames: `1,3,5`
- Range: `1-10`
- Mixed: `1,3-5,7`

Returns a multipart/related response containing uncompressed little-endian pixel
data, with transfer syntax `1.2.840.10008.1.2.1` in the response and part
content types. Compressed monochrome 8- and 16-bit frames are decoded using the
codecs enabled in the native build; unsupported codecs or compressed color
frames return an error rather than incorrectly labelled pixel data. Requests
that only accept another representation receive HTTP 406. Frame extraction
requires the `transcode` feature and currently requires a little-endian host.

**Status:** ✅ Implemented (Filesystem & S3)

### Retrieve Rendered

Retrieve rendered pixel data:

```
GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}/rendered
GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}/frames/{frame}/rendered
Accept: image/jpeg
```

Query parameters:
- `viewport` - Output dimensions (e.g., `512,512`)
- `quality` - JPEG quality 1-100
- `window` - Window center/width (e.g., `40,400`)

Both routes require `enableRendered: true` (default: false); otherwise they return
404. The selected-frame route is independent of `enableFrames`, which controls
raw multipart frame retrieval.

`frame` must be a single **1-based** positive integer. Invalid values (including
lists, zero, negatives, decimals, and overflow) and frames beyond NumberOfFrames
return **400** with a JSON `error`; missing NumberOfFrames means one frame.
There is no fallback to frame 1. The instance route retains its default
first-frame behavior.

Selected-frame rendering and compressed instance rendering decode only the
requested frame using the `transcode` feature (included in the default/native
build). The pixel decoder handles decoding, with a local RLE8 workaround for the
one-byte monochrome shift in dicom-transfer-syntax-registry 0.9.1.
They support unsigned/signed 8/16-bit MONOCHROME1/2, including compressed
CT transfer syntaxes supported by the pixel decoder (e.g. RLE and JPEG lossless).
Rescale and window values use the selected Enhanced per-frame functional group,
then the shared functional group, then root attributes. A `window` query overrides
the metadata window, not the rescale. MONOCHROME1 is inverted after windowing.
Without window metadata, 16-bit data is normalized to the selected frame's range.
Unsupported photometric interpretations (including compressed color) and decoding
failures return an explicit rendering error (500), never a misleading grayscale
preview.

Both routes accept JPEG (default) or PNG via `Accept`, and the same sizing and
quality parameters. For example:

```http
GET /studies/1.2.3/series/4.5.6/instances/7.8.9/frames/12/rendered?viewport=160,120&quality=80
Accept: image/jpeg
```

Compressed instance/thumbnail rendering and the selected-frame route require
`0.3.0-beta.8` or newer. In `0.3.0-beta.7`, instance rendering reads encapsulated
PixelData as raw bytes instead of decoding it, and the selected-frame route is
unavailable. Upgrade the native platform package together with the JavaScript
package; changing client URLs alone is insufficient.

**Status:** ✅ Implemented

## Image Rendering and Processing

The WADO-RS server includes comprehensive image rendering capabilities with automatic VOI LUT (Value of Interest Lookup Table) support, windowing, and format conversion.

### Automatic VOI LUT Support

When retrieving rendered images without manual windowing parameters, the server automatically applies VOI LUT from the DICOM file:

```javascript
// Automatic VOI LUT from file metadata
const response = await fetch(
    'http://localhost:8043/studies/1.2.3/series/4.5.6/instances/7.8.9/rendered'
);

const imageBlob = await response.blob();
// Image rendered with WindowCenter/WindowWidth from DICOM file
```

**Automatic Processing:**
- Reads `WindowCenter` and `WindowWidth` from DICOM file
- Applies `RescaleIntercept` and `RescaleSlope` for Hounsfield units (CT)
- Converts to 8-bit display range (0-255)
- Returns optimally windowed image

### Manual Windowing

Override automatic VOI LUT with custom window parameters:

```javascript
// Soft tissue window (CT)
const softTissue = await fetch(
    'http://localhost:8043/studies/.../instances/.../rendered?window=40,400'
);

// Lung window (CT)
const lung = await fetch(
    'http://localhost:8043/studies/.../instances/.../rendered?window=-600,1500'
);

// Bone window (CT)
const bone = await fetch(
    'http://localhost:8043/studies/.../instances/.../rendered?window=300,1500'
);
```

**Common CT Windowing Presets:**
- **Soft Tissue**: `window=40,400` - Optimal for abdomen, pelvis
- **Lung**: `window=-600,1500` - Optimal for chest/lungs
- **Bone**: `window=300,1500` - Optimal for skeletal structures
- **Brain**: `window=40,80` - Optimal for head CT

### Viewport Transformation

Resize images while maintaining aspect ratio:

```javascript
// Resize to 512x512 viewport
const resized = await fetch(
    'http://localhost:8043/studies/.../instances/.../rendered?viewport=512,512'
);

// Combined: resize + custom windowing
const combined = await fetch(
    'http://localhost:8043/studies/.../instances/.../rendered?viewport=512,512&window=40,400'
);
```

**Viewport Features:**
- Maintains original aspect ratio
- High-quality Lanczos3 resampling
- Supports any output dimensions

### Image Quality Control

Control JPEG compression quality:

```javascript
// High quality (90)
const highQuality = await fetch(
    'http://localhost:8043/studies/.../instances/.../rendered?quality=90'
);

// Medium quality (75, smaller file)
const mediumQuality = await fetch(
    'http://localhost:8043/studies/.../instances/.../rendered?quality=75'
);
```

**Quality Guidelines:**
- `90-100`: Diagnostic quality, larger files
- `75-89`: Good quality, balanced size
- `60-74`: Lower quality, smaller files

### Format Support

Request different image formats via Accept header:

```javascript
// JPEG (default)
const jpeg = await fetch(url, {
    headers: { 'Accept': 'image/jpeg' }
});

// PNG (lossless)
const png = await fetch(url, {
    headers: { 'Accept': 'image/png' }
});
```

### Complete Rendering Example

```javascript
import { WadoServer } from 'node-dicom-rs';

const server = new WadoServer(8043, {
    storageType: 'Filesystem',
    basePath: './dicom-storage',
    enableRendered: true,
    verbose: true
});

server.start();

// Example 1: Automatic VOI LUT
const auto = await fetch(
    'http://localhost:8043/studies/1.2.3/series/4.5.6/instances/7.8.9/rendered'
);
await saveImage(auto, 'automatic-windowing.jpg');

// Example 2: CT soft tissue window with resizing
const ct = await fetch(
    'http://localhost:8043/studies/1.2.3/series/4.5.6/instances/7.8.9/rendered?window=40,400&viewport=512,512&quality=90'
);
await saveImage(ct, 'ct-soft-tissue.jpg');

// Example 3: PNG format with automatic windowing
const png = await fetch(
    'http://localhost:8043/studies/1.2.3/series/4.5.6/instances/7.8.9/rendered',
    { headers: { 'Accept': 'image/png' } }
);
await saveImage(png, 'lossless.png');

async function saveImage(response, filename) {
    const buffer = await response.arrayBuffer();
    fs.writeFileSync(filename, Buffer.from(buffer));
}
```

### Retrieve Thumbnail

Retrieve thumbnail image:

```
GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}/thumbnail
Accept: image/jpeg
```

**Status:** Implemented

## Content Negotiation

The server supports content negotiation via the `Accept` header:

### DICOM Format (application/dicom)

Default format. Returns raw DICOM files.

```javascript
fetch(url, {
    headers: { 'Accept': 'application/dicom' }
});
```

### DICOM JSON (application/dicom+json)

Returns metadata as DICOM JSON:

```javascript
fetch(url, {
    headers: { 'Accept': 'application/dicom+json' }
});
```

**Example response:**

```json
{
  "00080005": {
    "vr": "CS",
    "Value": ["ISO_IR 100"]
  },
  "00080020": {
    "vr": "DA",
    "Value": ["20240101"]
  },
  "00100010": {
    "vr": "PN",
    "Value": [{"Alphabetic": "Doe^John"}]
  }
}
```

### DICOM XML (application/dicom+xml)

Returns metadata as DICOM XML.

**Status:** Not yet implemented

## Feature Flags

Control which endpoints are enabled:

```javascript
const config = {
    storageType: 'Filesystem',
    basePath: '/dicom/storage',
    
    // Enable/disable specific features
    enableMetadata: true,      // Metadata endpoints
    enableFrames: false,       // Frame retrieval
    enableRendered: false,     // Rendered images
    enableThumbnail: false,    // Thumbnail generation
    enableBulkdata: false,     // Bulkdata retrieval
};
```

Disabled endpoints return `404 Not Found`.

## Complete Example

```javascript
import { WadoServer } from 'node-dicom-rs';

// Configure server
const config = {
    storageType: 'Filesystem',
    basePath: './dicom-storage',
    enableMetadata: true,
    enableFrames: true,
    enableCors: true,
    verbose: true
};

// Start server
const server = new WadoServer(8043, config);
server.start();

// Retrieve DICOM instance
const response = await fetch(
    'http://localhost:8043/studies/1.2.3/series/4.5.6/instances/7.8.9',
    {
        headers: {
            'Accept': 'application/dicom'
        }
    }
);

if (response.ok) {
    const buffer = await response.arrayBuffer();
    console.log(`Retrieved DICOM file: ${buffer.byteLength} bytes`);
}

// Retrieve metadata as DICOM JSON
const metadataResponse = await fetch(
    'http://localhost:8043/studies/1.2.3/series/4.5.6/instances/7.8.9/metadata'
);

const metadata = await metadataResponse.json();
console.log('Metadata:', metadata);

// Stop server
server.stop();
```

## HTTP Status Codes

- `400 Bad Request`: invalid request parameters.
- `401 Unauthorized`: missing or invalid bearer token.
- `403 Forbidden`: valid token without access to the requested project or scope.
- `404 Not Found`: project or DICOM resource is unavailable, or a project is disabled.
- `406 Not Acceptable`: no supported representation matches the `Accept` header.
- `500 Internal Server Error`: retrieval or rendering failed.
- `501 Not Implemented`: requested representation is not implemented, such as DICOM XML.
- `503 Service Unavailable`: authorization keys could not be refreshed.

## Performance Considerations

### Storage Backend

- **Filesystem:** Fast for local storage, simple deployment
- **S3:** Scales horizontally, suitable for cloud deployments

### Caching

Consider implementing caching at the application level for frequently accessed instances.

### Multiple Instances

Persistent manifest adapters allow instances to share the same catalog. The
Memory adapter is local to one server process and does not synchronize changes
between instances.

## Deployment Topology

Route viewer requests through a reverse proxy to a private WADO listener. Keep
the original project-prefixed path and `Authorization` header intact.

```text
Viewer or client -> reverse proxy -> WADO-RS API -> manifest and object storage
```

- Send bearer tokens directly to WADO; do not proxy DICOM response bodies through an application server.
- Terminate TLS at the reverse proxy and restrict the WADO listener to trusted network traffic.
- For authenticated browser access, configure explicit CORS origins.
- Use a persistent manifest adapter when multiple server instances must share the same project catalog.
## References

- [DICOM Part 18 - Web Services](http://dicom.nema.org/medical/dicom/current/output/html/part18.html)
- [DICOMweb Standard](https://www.dicomstandard.org/using/dicomweb)
- [WADO-RS Specification](http://dicom.nema.org/medical/dicom/current/output/html/part18.html#sect_10.4)
