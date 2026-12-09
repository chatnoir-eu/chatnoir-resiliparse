// Copyright 2026 Kristian Rickert
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// End-to-end tests against a running fastwarc-grpc server.
//
//   FASTWARC_SERVER=localhost:50061 npm test
//
// Nothing here is mocked: every test sends real archives to the real server.

import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { createReadStream, readFileSync } from 'node:fs';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Readable } from 'node:stream';
import { setTimeout as sleep } from 'node:timers/promises';
import { after, describe, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import * as grpc from '@grpc/grpc-js';

import { connect, header, parseWarc, type ParseWarcConfig, type WarcRecord } from '../src/warc.ts';

const SERVER = process.env.FASTWARC_SERVER ?? 'localhost:50061';
const TEST_DATA = fileURLToPath(new URL('../../../../test-data/', import.meta.url));
const CLI = fileURLToPath(new URL('../src/cli.ts', import.meta.url));

const client = connect(SERVER);
after(() => client.close());

async function collect(file: string, config: ParseWarcConfig = {}, collectPayload = false) {
  const records: WarcRecord[] = [];
  const errors = [];
  for await (const event of parseWarc(client, createReadStream(TEST_DATA + file), config, { collectPayload })) {
    if (event.type === 'record') records.push(event.record);
    else errors.push(event.error);
  }
  return { records, errors };
}

describe('parseWarc', () => {
  for (const file of ['warcfile.warc', 'warcfile.warc.gz', 'warcfile.warc.zst', 'warcfile.warc.lz4']) {
    test(`reads all 50 records from ${file}`, async () => {
      const { records, errors } = await collect(file);
      assert.equal(errors.length, 0);
      assert.equal(records.length, 50);
      assert.equal(records[0]!.metadata.recordType, 'WARC_RECORD_TYPE_WARCINFO');
    });
  }

  test('server-side filters only return what we asked for', async () => {
    const { records } = await collect('warcfile.warc.gz', {
      recordTypes: ['WARC_RECORD_TYPE_RESPONSE'],
      includePayload: false,
    });
    assert.equal(records.length, 16);
    assert.ok(records.every((r) => r.metadata.recordType === 'WARC_RECORD_TYPE_RESPONSE'));
    // No payload requested: nothing was streamed for any record.
    assert.ok(records.every((r) => r.payloadLength === 0));
  });

  test('payloads are reassembled from their chunks', async () => {
    const { records } = await collect(
      'warcfile.warc.gz',
      { recordTypes: ['WARC_RECORD_TYPE_RESPONSE'], payloadChunkSize: 4096, decodeHttpPayload: 'AUTO_DECODE_NONE' },
      true,
    );
    const page = records.find(
      (r) => header(r.metadata.warcHeaders, 'WARC-Target-URI') === 'http://0900-hovenier.nl/gelderland/oosterbeek/',
    );
    assert.ok(page);
    // Raw payload: what we got must be exactly what the archive declared.
    assert.equal(page.payload!.length, Number(page.metadata.contentLength));
    assert.equal(page.metadata.httpCharset, 'utf-8'); // the server lower-cases it
    const html = new TextDecoder('utf-8').decode(page.payload);
    assert.match(html, /<title>Hovenier in Oosterbeek nodig\?<\/title>/);
  });

  test('a file that is not a WARC ends with one non-recoverable error', async () => {
    const events = [];
    for await (const event of parseWarc(client, Readable.from([Buffer.from('not a warc\n')]), {})) {
      events.push(event);
    }
    assert.equal(events.length, 1);
    assert.equal(events[0]!.type, 'error');
    assert.equal(events[0]!.type === 'error' && events[0]!.error.recoverable, false);
  });

  test('a server that is not there fails the call with UNAVAILABLE', async () => {
    const nowhere = connect('localhost:1');
    try {
      await assert.rejects(
        async () => {
          for await (const _ of parseWarc(nowhere, createReadStream(TEST_DATA + 'warcfile.warc.gz'), {})) {
            // nothing arrives
          }
        },
        (error: grpc.ServiceError) => error.code === grpc.status.UNAVAILABLE,
      );
    } finally {
      nowhere.close();
    }
  });

  test('stopping early cancels the call and frees the parser slot', { timeout: 30_000 }, async () => {
    // The server has 32 parser slots by default. If breaking out of the loop
    // left calls running, we'd run out of slots well before 40 rounds and see
    // RESOURCE_EXHAUSTED.
    for (let round = 0; round < 40; round++) {
      for await (const _ of parseWarc(client, createReadStream(TEST_DATA + 'warcfile.warc.gz'), {})) {
        break;
      }
    }
    const { records } = await collect('warcfile.warc.gz');
    assert.equal(records.length, 50);
  });

  test('a slow reader slows down the upload', async () => {
    // 300 copies of the sample, about 40 MB, counted as the upload pulls them.
    // If we didn't respect flow control, all of it would be pulled at once.
    const sample = readFileSync(TEST_DATA + 'warcfile.warc.gz');
    const total = 300 * sample.length;
    let pulled = 0;
    const archive = Readable.from(
      (function* () {
        for (let i = 0; i < 300; i++) {
          pulled += sample.length;
          yield sample;
        }
      })(),
    );

    let records = 0;
    let pulledAfter1500 = 0;
    for await (const event of parseWarc(client, archive, { includePayload: false })) {
      if (event.type !== 'record') continue;
      records++;
      if (records === 1500) pulledAfter1500 = pulled;
      if (records < 1500) await sleep(1); // a deliberately slow consumer
    }

    assert.equal(records, 15000);
    assert.equal(pulled, total);
    // A tenth of the records consumed, and a good part of the archive still
    // not read: the upload waited for us.
    assert.ok(pulledAfter1500 < total * 0.75, `pulled ${pulledAfter1500} of ${total} bytes after 1500 records`);
  });
});

describe('warc-summary CLI', () => {
  const run = promisify(execFile);

  test('prints one line per response with its title', async () => {
    const { stdout, stderr } = await run(process.execPath, [
      CLI, '--server', SERVER, '--types', 'response', '--titles', TEST_DATA + 'warcfile.warc.gz',
    ]);
    const lines = stdout.trim().split('\n');
    assert.equal(lines.length, 16);
    assert.ok(lines.some((l) => l.includes('http://0900-hovenier.nl/gelderland/oosterbeek/') && l.includes('"Hovenier in Oosterbeek nodig?"')));
    // stderr carries the column names and the summary, stdout only records.
    assert.match(stderr, /^type +st +content type +length +URL +title\n16 records in /);
  });

  test('exits with 1 when the archive is broken', async () => {
    await assert.rejects(run(process.execPath, [CLI, '--server', SERVER, CLI]), (error: { code: number; stderr: string }) => {
      assert.equal(error.code, 1);
      assert.match(error.stderr, /stopped at the start of the input: Invalid WARC header/);
      return true;
    });
  });

  test('says how far it got when the archive breaks half way', async () => {
    // Damage the start of the fourth record. The server reports a framing
    // error without a position, so the CLI names the last record it could read.
    const archive = await readFile(TEST_DATA + 'warcfile.warc');
    const fourth = archive.indexOf('WARC/1.0', archive.indexOf('WARC/1.0', archive.indexOf('WARC/1.0', 1) + 1) + 1);
    archive.write('XARC', fourth);
    const dir = await mkdtemp(join(tmpdir(), 'warc-summary-'));
    const broken = join(dir, 'broken.warc');
    await writeFile(broken, archive);
    try {
      await assert.rejects(run(process.execPath, [CLI, '--server', SERVER, broken]), (error: { code: number; stdout: string; stderr: string }) => {
        assert.equal(error.code, 1);
        assert.equal(error.stdout.trim().split('\n').length, 3);
        assert.match(error.stderr, /stopped after the record at byte 1428: Invalid WARC header/);
        return true;
      });
    } finally {
      await rm(dir, { recursive: true });
    }
  });
});
