#!/usr/bin/env node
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

// warc-summary: stream a WARC file through fastwarc-grpc and print one line
// per record.
//
//   node src/cli.ts [--server host:port] [--types response,request] [--titles] FILE
//
// FILE may be "-" to read from stdin, so this works too:
//
//   curl -s https://example.org/some.warc.gz | node src/cli.ts -

import { createReadStream } from 'node:fs';
import { parseArgs } from 'node:util';
import * as grpc from '@grpc/grpc-js';

import { connect, header, httpStatus, parseWarc, type ParseWarcConfig, type WarcRecord } from './warc.ts';

const USAGE = 'usage: warc-summary [--server host:port] [--types response,request,...] [--titles] FILE';

// [start-args]
const { values: flags, positionals } = parseArgs({
  options: {
    server: { type: 'string', default: process.env.FASTWARC_SERVER ?? 'localhost:50061' },
    types: { type: 'string' },
    titles: { type: 'boolean', default: false },
    help: { type: 'boolean', short: 'h', default: false },
  },
  allowPositionals: true,
});

if (flags.help || positionals.length !== 1) {
  console.error(USAGE);
  process.exit(flags.help ? 0 : 2);
}

const config: ParseWarcConfig = {
  // "response,request" -> ["WARC_RECORD_TYPE_RESPONSE", "WARC_RECORD_TYPE_REQUEST"]
  recordTypes: flags.types?.split(',').map((t) => `WARC_RECORD_TYPE_${t.trim().toUpperCase()}`) as ParseWarcConfig['recordTypes'],
  // Titles need the decoded HTML. Without them we don't need payloads at all,
  // and the server can skip sending them.
  includePayload: flags.titles,
  decodeHttpPayload: flags.titles ? 'AUTO_DECODE_ALL' : undefined,
  responseBatchSize: 64,
};
// [end-args]

// Piping into `head` closes stdout early. That's not an error worth a stack trace.
process.stdout.on('error', (error: NodeJS.ErrnoException) => {
  if (error.code === 'EPIPE') process.exit(0);
  throw error;
});

const file = positionals[0]!;
const input = file === '-' ? process.stdin : createReadStream(file);
const client = connect(flags.server!);

// [start-main]
let records = 0;
let failed = false;
// Where the last record the server could read begins.
let lastGood: string | undefined;
const started = performance.now();

// Column names go to stderr, so piped output holds nothing but records.
const columns = ['type'.padEnd(8), 'st'.padEnd(3), 'content type'.padEnd(24), 'length'.padStart(8), 'URL'];
if (flags.titles) columns.push('title');
console.error(columns.join('  '));

try {
  for await (const event of parseWarc(client, input, config, { collectPayload: flags.titles })) {
    if (event.type === 'error') {
      const { recoverable, streamPos, message } = event.error;
      if (recoverable) {
        console.error(`! skipped record at byte ${streamPos}: ${message}`);
        lastGood = streamPos;
      } else {
        // A framing error carries no position of its own (the server sends
        // 0), so we say how far the readable part of the archive went.
        const where = lastGood === undefined ? 'at the start of the input' : `after the record at byte ${lastGood}`;
        console.error(`! stopped ${where}: ${message}`);
        failed = true;
      }
      continue;
    }
    records++;
    lastGood = event.record.metadata.streamPos;
    console.log(describe(event.record));
  }
} catch (error) {
  // A failed call (server down, bad request, deadline...) arrives as an
  // exception carrying a numeric gRPC status code. Anything else, such as a
  // file we couldn't open, is a plain Node.js error.
  const { code, details } = error as grpc.ServiceError;
  console.error(typeof code === 'number' ? `gRPC ${grpc.status[code]}: ${details}` : String(error));
  failed = true;
} finally {
  client.close();
}

const seconds = ((performance.now() - started) / 1000).toFixed(2);
console.error(`${records} records in ${seconds} s`);
process.exitCode = failed ? 1 : 0;
// [end-main]

// [start-describe]
function describe({ metadata, payload }: WarcRecord): string {
  const type = metadata.recordType.replace('WARC_RECORD_TYPE_', '').toLowerCase();
  const columns = [
    type.padEnd(8),
    String(httpStatus(metadata) ?? '-').padEnd(3),
    (metadata.httpContentType ?? '-').padEnd(24),
    metadata.contentLength.padStart(8), // a string: uint64 can exceed Number.MAX_SAFE_INTEGER
    header(metadata.warcHeaders, 'WARC-Target-URI') ?? '-',
  ];
  if (payload) {
    columns.push(JSON.stringify(title(payload, metadata.httpCharset) ?? ''));
  }
  return columns.join('  ');
}

/** The text of the <title> element, decoded with the charset the page declared. */
function title(html: Buffer, charset: string | undefined): string | undefined {
  let text: string;
  try {
    text = new TextDecoder(charset ?? 'utf-8').decode(html);
  } catch {
    text = html.toString('utf8'); // a charset label TextDecoder doesn't know
  }
  return /<title[^>]*>([^<]*)<\/title>/i.exec(text)?.[1]?.replace(/\s+/g, ' ').trim();
}
// [end-describe]
