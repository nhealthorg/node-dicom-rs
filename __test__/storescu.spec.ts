import test from 'ava'
import { createServer as createHttpServer } from 'node:http'
import { createConnection, createServer as createNetServer, type Server } from 'node:net'
import { readFile } from 'node:fs/promises'
import { createHash, randomUUID } from 'node:crypto'
import { CreateBucketCommand, DeleteBucketCommand, DeleteObjectCommand, DeleteObjectsCommand, ListObjectVersionsCommand, PutBucketVersioningCommand, PutObjectCommand, S3Client } from '@aws-sdk/client-s3'
import { DicomServiceEvent, ResultStatus, StoreScu } from '../index.js'

const fixture = './__test__/fixtures/test.dcm'

function listen(server: Server) {
  return new Promise<number>((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', () => {
      const address = server.address()
      if (!address || typeof address === 'string') return reject(new Error('Expected TCP address'))
      resolve(address.port)
    })
  })
}

function close(server: Server) {
  return new Promise<void>((resolve, reject) => server.close(error => error ? reject(error) : resolve()))
}

function requiredEnv(name: string): string {
  const value = process.env[name]
  if (!value) throw new Error(`Missing test environment variable: ${name}`)
  return value
}

test('empty transfers reject without terminating Node', async t => {
  const sender = new StoreScu({ addr: '127.0.0.1:11112' })
  await t.throwsAsync(sender.send(), { message: /No supported files/ })
  sender.clean()
})

test('native events are correlated, redacted and isolated between transfers', async t => {
  const server = createNetServer(socket => socket.resume())
  const port = await listen(server)
  try {
    const groups = await Promise.all(['corr-one', 'corr-two'].map(async correlationId => {
      const events: DicomServiceEvent[] = []
      let completed!: () => void
      const terminal = new Promise<void>(resolve => { completed = resolve })
      const sender = new StoreScu({ addr: `SECRET_SOURCE@127.0.0.1:${port}`, calledAeTitle: 'SECRET_TARGET', timeoutSeconds: 1 })
      sender.addFile(fixture)
      await t.throwsAsync(sender.send({ correlationId, nativeDebug: true, onEvent: (_, event) => {
        events.push(event)
        if (event.event === 'transfer.failed') completed()
      } }), { message: /Association timed out/ })
      await terminal
      return events
    }))
    for (const [index, events] of groups.entries()) {
      t.true(events.every(event => event.correlationId === ['corr-one', 'corr-two'][index]))
      t.is(new Set(events.map(event => event.transferId)).size, 1)
      t.true(events.some(event => event.event === 'association.start'))
      t.true(events.some(event => event.component.startsWith('dicom_ul') && event.level === 'warn'))
      t.true(events.some(event => event.event === 'transfer.failed' && event.data.errorCode === 'ASSOCIATION_TIMEOUT'))
      t.notRegex(JSON.stringify(events), /SECRET_SOURCE|SECRET_TARGET|test\.dcm|1\.2\.840/)
    }
    t.not(groups[0][0].transferId, groups[1][0].transferId)
  } finally {
    await close(server)
  }
})

test('throwing native event callbacks do not terminate the transfer', async t => {
  const sender = new StoreScu({ addr: '127.0.0.1:11112' })
  let completed!: () => void
  const terminal = new Promise<void>(resolve => { completed = resolve })
  await t.throwsAsync(sender.send({ onEvent: (_, event) => {
    if (event.event === 'transfer.failed') completed()
    throw new Error('subscriber failure')
  } }), { message: /No supported files/ })
  await terminal
  t.is(sender.getEventMetrics().pending, 0)
  t.is(sender.getEventMetrics().callbackErrors, 2)
})

test('native event queue remains bounded while Node is blocked', async t => {
  const server = createNetServer(socket => socket.resume())
  const port = await listen(server)
  try {
    const sender = new StoreScu({ addr: `127.0.0.1:${port}`, verbose: true, timeoutSeconds: 10 })
    for (let index = 0; index < 1500; index++) sender.addFile(fixture)
    const transfer = sender.send({ nativeDebug: true, onEvent: () => {} })
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1500)
    const metrics = sender.getEventMetrics()
    sender.abort()
    await t.throwsAsync(transfer, { message: /Transfer aborted/ })
    t.true(metrics.pending <= 128)
    t.true(metrics.droppedNormal > 0)
  } finally {
    await close(server)
  }
})

test('invalid correlation IDs reject without preventing a retry', async t => {
  const sender = new StoreScu({ addr: '127.0.0.1:11112' })
  await t.throwsAsync(sender.send({ correlationId: 'patient name', onEvent: () => {} }), { message: /correlationId/ })
  await t.throwsAsync(sender.send(), { message: /No supported files/ })
})

test('association timeout rejects instead of reporting success', async t => {
  const server = createNetServer(socket => socket.resume())
  const port = await listen(server)
  try {
    const sender = new StoreScu({ addr: `127.0.0.1:${port}`, timeoutSeconds: 1 })
    sender.addFile(fixture)
    await t.throwsAsync(sender.send(), { message: /Association timed out/ })
  } finally {
    await close(server)
  }
})

test('abort closes the association and prevents parallel retries', async t => {
  let connected!: () => void
  const connection = new Promise<void>(resolve => { connected = resolve })
  const server = createNetServer(socket => {
    socket.resume()
    connected()
  })
  const port = await listen(server)
  try {
    const sender = new StoreScu({ addr: `127.0.0.1:${port}`, timeoutSeconds: 5 })
    sender.addFile(fixture)
    const transfer = sender.send()
    await connection
    await t.throwsAsync(sender.send(), { message: /already active/ })
    sender.abort()
    sender.abort()
    await t.throwsAsync(transfer, { message: /Transfer aborted/ })
    sender.clean()
    await t.throwsAsync(sender.send(), { message: /No supported files/ })
  } finally {
    await close(server)
  }
})

test('S3 addFile reads the exact key without listing and reports access errors', async t => {
  const requests: string[] = []
  const server = createHttpServer((request, response) => {
    requests.push(request.url ?? '')
    response.writeHead(403)
    response.end()
  })
  const port = await listen(server)
  try {
    const sender = new StoreScu({
      addr: '127.0.0.1:11112',
      timeoutSeconds: 2,
      s3Config: { endpoint: `http://127.0.0.1:${port}`, bucket: 'bucket', accessKey: 'key', secretKey: 'secret' }
    })
    sender.addFile('folder/instance.dcm')
    await t.throwsAsync(sender.send(), { message: /S3 read failed.*403/ })
    t.true(requests.length > 0)
    t.true(requests.every(path => path === '/bucket/folder/instance.dcm'))
  } finally {
    await close(server)
  }
})

test('S3 metadata read times out', async t => {
  const server = createHttpServer(() => {})
  const port = await listen(server)
  try {
    const sender = new StoreScu({
      addr: '127.0.0.1:11112', timeoutSeconds: 1,
      s3Config: { endpoint: `http://127.0.0.1:${port}`, bucket: 'bucket', accessKey: 'key', secretKey: 'secret' }
    })
    sender.addFile('instance.dcm')
    await t.throwsAsync(sender.send(), { message: /S3 read timed out/ })
  } finally {
    server.closeAllConnections()
    await close(server)
  }
})

test('S3 inputs accept independently optional version and integrity metadata', t => {
  const sender = new StoreScu({ addr: '127.0.0.1:11112', s3Config: { bucket: 'bucket', accessKey: 'key', secretKey: 'secret' } })
  const valid = { key: 'instance.dcm', versionId: 'v1', sizeBytes: 3, sha256: '0'.repeat(64) }
  const combinations = [
    { key: valid.key },
    { key: valid.key, versionId: valid.versionId },
    { key: valid.key, sizeBytes: valid.sizeBytes },
    { key: valid.key, sha256: valid.sha256 },
    { key: valid.key, versionId: valid.versionId, sizeBytes: valid.sizeBytes },
    { key: valid.key, versionId: valid.versionId, sha256: valid.sha256 },
    { key: valid.key, sizeBytes: valid.sizeBytes, sha256: valid.sha256 },
    valid,
  ]
  for (const combination of combinations) {
    t.notThrows(() => sender.addS3File(combination))
    sender.clean()
  }
  t.throws(() => sender.addS3File({ key: '' }), { message: /key/ })
  t.throws(() => sender.addS3File({ key: valid.key, versionId: null as unknown as string }), { message: /versionId/ })
  t.throws(() => sender.addS3File({ key: valid.key, sizeBytes: null as unknown as number }), { message: /sizeBytes/ })
  t.throws(() => sender.addS3File({ key: valid.key, sha256: null as unknown as string }), { message: /sha256/ })
  for (const versionId of ['', 'null']) {
    t.throws(() => sender.addS3File({ ...valid, versionId }), { message: /versionId/ })
  }
  for (const sizeBytes of [-1, 1.5, Number.MAX_SAFE_INTEGER + 1, Number.NaN, Number.POSITIVE_INFINITY]) {
    t.throws(() => sender.addS3File({ ...valid, sizeBytes }), { message: /sizeBytes/ })
  }
  t.throws(() => sender.addS3File({ ...valid, sha256: 'not-a-hash' }), { message: /sha256/ })
  t.throws(() => new StoreScu({ addr: '127.0.0.1:11112' }).addS3File(valid), { message: /s3Config/ })
})

test('S3 reads use the current version by default and independently verify supplied metadata', async t => {
  const bytes = await readFile(fixture)
  const requests: string[] = []
  const server = createHttpServer((request, response) => {
    requests.push(request.url ?? '')
    response.writeHead(200, { 'Content-Length': bytes.length })
    response.end(bytes)
  })
  const port = await listen(server)
  try {
    const config = { endpoint: `http://127.0.0.1:${port}`, bucket: 'bucket', accessKey: 'key', secretKey: 'secret' }
    const versionId = 'v+ /?&%'
    const sha256 = createHash('sha256').update(bytes).digest('hex')
    const cases = [
      { input: { key: 'instance.dcm' }, queryVersion: null },
      { input: { key: 'instance.dcm', versionId }, queryVersion: versionId },
      { input: { key: 'instance.dcm', sizeBytes: bytes.length }, queryVersion: null },
      { input: { key: 'instance.dcm', sha256 }, queryVersion: null },
      { input: { key: 'instance.dcm', versionId, sizeBytes: bytes.length }, queryVersion: versionId },
      { input: { key: 'instance.dcm', versionId, sha256 }, queryVersion: versionId },
      { input: { key: 'instance.dcm', sizeBytes: bytes.length, sha256 }, queryVersion: null },
      { input: { key: 'instance.dcm', versionId, sizeBytes: bytes.length, sha256 }, queryVersion: versionId },
    ]

    for (const { input, queryVersion } of cases) {
      const sender = new StoreScu({ addr: '127.0.0.1:1', s3Config: config })
      sender.addS3File(input)
      await t.throwsAsync(sender.send())
      sender.clean()
      const requestUrl = new URL(requests.at(-1)!, 'http://localhost')
      t.is(requestUrl.searchParams.get('versionId'), queryVersion)
      t.is(requestUrl.pathname, '/bucket/instance.dcm')
    }

    for (const input of [
      { key: 'instance.dcm', sizeBytes: bytes.length + 1 },
      { key: 'instance.dcm', sha256: '0'.repeat(64) },
    ]) {
      const sender = new StoreScu({ addr: '127.0.0.1:1', s3Config: config })
      sender.addS3File(input)
      await t.throwsAsync(sender.send(), { message: /mismatch/ })
      sender.clean()
      t.is(new URL(requests.at(-1)!, 'http://localhost').searchParams.get('versionId'), null)
    }

    const requestCount = requests.length
    const serverMissingVersion = createHttpServer((request, response) => {
      requests.push(request.url ?? '')
      response.writeHead(404, { 'Content-Length': 0 })
      response.end()
    })
    const missingPort = await listen(serverMissingVersion)
    try {
      const sender = new StoreScu({ addr: '127.0.0.1:1', s3Config: { ...config, endpoint: `http://127.0.0.1:${missingPort}` } })
      sender.addS3File({ key: 'instance.dcm', versionId })
      await t.throwsAsync(sender.send(), { message: /S3 read failed/ })
      const failedReadRequests = requests.slice(requestCount)
      t.true(failedReadRequests.length > 0)
      t.true(failedReadRequests.every(path => new URL(path, 'http://localhost').searchParams.get('versionId') === versionId))
    } finally {
      await close(serverMissingVersion)
    }
  } finally {
    await close(server)
  }
})

const realS3Test = process.env.STORESCU_S3_ENDPOINT && process.env.STORESCU_TEST_ADDR ? test.serial : test.skip
realS3Test('versioned S3 objects are verified and sent to a real PACS', async t => {
  const endpoint = requiredEnv('STORESCU_S3_ENDPOINT')
  const accessKeyId = requiredEnv('STORESCU_S3_ACCESS_KEY')
  const secretAccessKey = requiredEnv('STORESCU_S3_SECRET_KEY')
  const bucket = `storescu-test-${randomUUID()}`
  const client = new S3Client({ endpoint, region: 'us-east-1', credentials: { accessKeyId, secretAccessKey }, forcePathStyle: true })
  const bytes = await readFile(fixture)
  const key = 'study/instance.dcm'
  let created = false
  try {
    await client.send(new CreateBucketCommand({ Bucket: bucket }))
    created = true
    await client.send(new PutBucketVersioningCommand({ Bucket: bucket, VersioningConfiguration: { Status: 'Enabled' } }))
    const older = await client.send(new PutObjectCommand({ Bucket: bucket, Key: key, Body: bytes }))
    const newer = await client.send(new PutObjectCommand({ Bucket: bucket, Key: key, Body: Buffer.from('not a DICOM object') }))
    t.truthy(older.VersionId)
    t.not(older.VersionId, newer.VersionId)
    if (!older.VersionId || !newer.VersionId) throw new Error('S3 did not return version IDs')
    const config = { endpoint, bucket, accessKey: accessKeyId, secretKey: secretAccessKey }
    const source = { key, versionId: older.VersionId, sizeBytes: bytes.length, sha256: createHash('sha256').update(bytes).digest('hex') }
    const sender = new StoreScu({ addr: requiredEnv('STORESCU_TEST_ADDR'), s3Config: config, timeoutSeconds: 10 })
    sender.addS3File(source)
    t.is((await sender.send())[0].status, ResultStatus.Success)
    sender.clean()
    for (const optionalMetadata of [
      { key, versionId: older.VersionId, sizeBytes: bytes.length },
      { key, versionId: older.VersionId, sha256: source.sha256 },
      { key, versionId: older.VersionId },
    ]) {
      sender.addS3File(optionalMetadata)
      t.is((await sender.send())[0].status, ResultStatus.Success)
      sender.clean()
    }
    sender.addS3File({ ...source, sha256: '0'.repeat(64) })
    await t.throwsAsync(sender.send(), { message: /SHA-256 mismatch/ })
    sender.clean()
    sender.addS3File({ ...source, versionId: newer.VersionId })
    await t.throwsAsync(sender.send(), { message: /size mismatch/ })
    await client.send(new DeleteObjectCommand({ Bucket: bucket, Key: key, VersionId: older.VersionId }))
    sender.clean()
    sender.addS3File(source)
    await t.throwsAsync(sender.send(), { message: /S3 read failed/ })
  } finally {
    if (created) {
      const versions = await client.send(new ListObjectVersionsCommand({ Bucket: bucket }))
      const objects = [...(versions.Versions || []), ...(versions.DeleteMarkers || [])].map(({ Key, VersionId }) => ({ Key, VersionId }))
      if (objects.length) await client.send(new DeleteObjectsCommand({ Bucket: bucket, Delete: { Objects: objects } }))
      await client.send(new DeleteBucketCommand({ Bucket: bucket }))
    }
    client.destroy()
  }
})

const pacsTest = process.env.STORESCU_TEST_ADDR ? test.serial : test.skip
pacsTest('a missing C-STORE response produces correlated timeout events', async t => {
  const pacs = new URL(`tcp://${requiredEnv('STORESCU_TEST_ADDR').split('@').pop()}`)
  let droppedResponse = false
  const proxy = createNetServer(client => {
    const upstream = createConnection({ host: pacs.hostname, port: Number(pacs.port) })
    client.pipe(upstream)
    let buffer = Buffer.alloc(0)
    upstream.on('data', chunk => {
      buffer = Buffer.concat([buffer, typeof chunk === 'string' ? Buffer.from(chunk) : chunk])
      while (buffer.length >= 6 && buffer.length >= 6 + buffer.readUInt32BE(2)) {
        const length = 6 + buffer.readUInt32BE(2)
        const pdu = buffer.subarray(0, length)
        buffer = buffer.subarray(length)
        if (pdu[0] === 4) droppedResponse = true
        else client.write(pdu)
      }
    })
    client.on('close', () => upstream.destroy())
    upstream.on('close', () => client.destroy())
    upstream.on('error', () => client.destroy())
    client.on('error', () => upstream.destroy())
  })
  const port = await listen(proxy)
  try {
    const sender = new StoreScu({ addr: `127.0.0.1:${port}`, timeoutSeconds: 2 })
    sender.addFile(fixture)
    const events: DicomServiceEvent[] = []
    let completed!: () => void
    const terminal = new Promise<void>(resolve => { completed = resolve })
    await t.throwsAsync(sender.send({ correlationId: 'rsp-timeout', nativeDebug: true, onEvent: (_, event) => {
      events.push(event)
      if (event.event === 'transfer.failed') completed()
    } }), { message: /C-STORE timed out/ })
    await terminal
    t.true(droppedResponse)
    t.true(events.some(event => event.event === 'cstore.await_response'))
    t.false(events.some(event => event.event === 'cstore.response'))
    t.true(events.some(event => event.event === 'file.failed' && event.data.errorCode === 'C_STORE_TIMEOUT'))
    t.true(events.some(event => event.event === 'transfer.failed' && event.data.errorCode === 'C_STORE_TIMEOUT'))
    t.true(events.every(event => event.correlationId === 'rsp-timeout'))
  } finally {
    await close(proxy)
  }
})

pacsTest('events from concurrent workers keep one transfer correlation', async t => {
  const sender = new StoreScu({ addr: requiredEnv('STORESCU_TEST_ADDR'), concurrency: 3, timeoutSeconds: 5 })
  for (let index = 0; index < 9; index++) sender.addFile(fixture)
  const events: DicomServiceEvent[] = []
  let completed!: () => void
  const terminal = new Promise<void>(resolve => { completed = resolve })
  t.is((await sender.send({ correlationId: 'multi-worker', onEvent: (_, event) => {
    events.push(event)
    if (event.event === 'transfer.completed') completed()
  } }))[0].status, ResultStatus.Success)
  await terminal
  t.is(events.filter(event => event.event === 'association.start').length, 3)
  t.is(events.filter(event => event.event === 'file.success').length, 9)
  t.true(events.every(event => event.correlationId === 'multi-worker'))
  t.is(new Set(events.map(event => event.transferId)).size, 1)
  t.is(new Set(events.map(event => event.eventId)).size, events.length)
})

pacsTest('pinned S3 content is revalidated immediately before C-STORE', async t => {
  const bytes = await readFile(fixture)
  const changed = Buffer.from(bytes)
  changed[changed.length - 1] ^= 1
  let requests = 0
  const server = createHttpServer((_request, response) => {
    requests++
    const body = requests === 1 ? bytes : changed
    response.writeHead(200, { 'Content-Length': body.length })
    response.end(body)
  })
  const port = await listen(server)
  try {
    const sender = new StoreScu({ addr: requiredEnv('STORESCU_TEST_ADDR'), timeoutSeconds: 5,
      s3Config: { endpoint: `http://127.0.0.1:${port}`, bucket: 'bucket', accessKey: 'key', secretKey: 'secret' } })
    sender.addS3File({ key: 'instance.dcm', versionId: 'v1', sizeBytes: bytes.length, sha256: createHash('sha256').update(bytes).digest('hex') })
    const events: DicomServiceEvent[] = []
    let completed!: () => void
    const terminal = new Promise<void>(resolve => { completed = resolve })
    await t.throwsAsync(sender.send({ onEvent: (_, event) => {
      events.push(event)
      if (event.event === 'transfer.failed') completed()
    } }), { message: /SHA-256 mismatch/ })
    await terminal
    t.true(events.some(event => event.event === 'file.failed' && event.data.errorCode === 'S3_INTEGRITY_MISMATCH'))
    t.is(requests, 2)
  } finally {
    await close(server)
  }
})

pacsTest('local and S3 sources transfer to a real PACS', async t => {
  const bytes = await readFile(fixture)
  const requests: string[] = []
  const s3 = createHttpServer((request, response) => {
    requests.push(request.url ?? '')
    response.writeHead(200, { 'Content-Length': bytes.length })
    response.end(bytes)
  })
  const s3Port = await listen(s3)
  try {
    const local = new StoreScu({ addr: requiredEnv('STORESCU_TEST_ADDR'), timeoutSeconds: 5 })
    local.addFile(fixture)
    const events: DicomServiceEvent[] = []
    let completed!: () => void
    const terminal = new Promise<void>(resolve => { completed = resolve })
    t.is((await local.send({ nativeDebug: true, onEvent: (_, event) => {
      events.push(event)
      if (event.event === 'transfer.completed') completed()
    } }))[0].status, ResultStatus.Success)
    await terminal
    t.true(events.some(event => event.event === 'cstore.send'))
    t.true(events.some(event => event.event === 'cstore.await_response'))
    t.true(events.some(event => event.event === 'cstore.response' && event.data.dicomStatus === 0))

    const remote = new StoreScu({
      addr: requiredEnv('STORESCU_TEST_ADDR'),
      timeoutSeconds: 5,
      s3Config: { endpoint: `http://127.0.0.1:${s3Port}`, bucket: 'bucket', accessKey: 'key', secretKey: 'secret' }
    })
    remote.addFile('folder/instance.dcm')
    t.is((await remote.send())[0].status, ResultStatus.Success)
    t.deepEqual(requests, ['/bucket/folder/instance.dcm', '/bucket/folder/instance.dcm'])
  } finally {
    await close(s3)
  }
})