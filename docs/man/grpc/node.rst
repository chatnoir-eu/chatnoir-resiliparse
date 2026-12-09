.. _grpc-node:

Tutorial: A WARC Command-Line Tool in Node.js
=============================================

In this tutorial we write ``warc-summary``, a TypeScript command-line tool that streams a WARC file through the
FastWARC gRPC service and prints one line per record:

.. code-block:: console

    $ node src/cli.ts ../../../test-data/warcfile.warc.gz
    type      st   content type                length  URL
    warcinfo  -    -                              501  -
    request   -    -                                0  http://003338.cn/l41/481397.html
    response  200  text/html                    36331  http://003338.cn/l41/481397.html
    metadata  -    -                              201  http://003338.cn/l41/481397.html
    ...
    50 records in 0.04 s

It is a small program, but it has to get the same things right as any real client: generating types from the proto
files, uploading a file without loading it into memory, turning the stream of events back into records, and stopping
cleanly on errors or when the caller loses interest. The gRPC part is a reusable module, so the CLI itself is only a
few lines of ordinary Node.js.

We assume you have read :ref:`grpc-manual` and know how ``record_start``, ``payload_chunk`` and ``record_end`` make up
a record. All the code shown on this page comes from the finished project in ``fastwarc-grpc/examples/node``.

.. contents:: On this page
   :local:
   :depth: 1


What You Need
-------------

* Node.js 22.18 or newer. It runs ``.ts`` files directly by stripping the type annotations, so there is no build step.
  TypeScript is only used for type checking.
* A running ``fastwarc-grpc`` server on ``localhost:50061``, see :ref:`grpc-manual`.
* A clone of the Resiliparse repository. The example loads the proto files from it and uses its sample archives.


Setting Up the Project
----------------------

The example already contains a ``package.json`` with every dependency pinned to the version we tested, and a
``package-lock.json``. Inside ``fastwarc-grpc/examples/node``, install them with:

.. code-block:: bash

    npm install

This installs two packages that the program uses: ``@grpc/grpc-js``, the gRPC implementation for Node.js, and
``@grpc/proto-loader``, which reads ``.proto`` files at runtime. It also installs ``typescript`` and ``@types/node``,
which are only needed for type checking. If you are starting a new project of your own instead, add the same packages
with ``npm install @grpc/grpc-js @grpc/proto-loader`` and ``npm install --save-dev typescript @types/node``.

Loading the proto files at runtime keeps the project simple: no ``protoc`` and no generated JavaScript. The catch is
that a service loaded at runtime has no types. ``proto-loader`` comes with a second tool for that,
``proto-loader-gen-types``, which writes TypeScript interfaces describing what the loader will produce. We run it from
an npm script:

.. literalinclude:: ../../../fastwarc-grpc/examples/node/package.json
   :language: json
   :class: wrap-lines
   :start-at: "scripts"
   :end-before: "dependencies"

``prepare`` runs after every ``npm install``, so the types are always there. ``-I`` points at the repository's proto
directory, and the file name is relative to it, because ``warc_service.proto`` imports ``fastwarc/v1/warc.proto`` by
that path. ``--importFileExtension=.ts`` makes the generated files import each other with a ``.ts`` extension, which
Node needs to run them without a build step. ``--longs``, ``--enums``, ``--defaults`` and ``--oneofs`` control how
protobuf values become JavaScript values. We come back to them in the next section.


Connecting
----------

This function loads the service and creates a client:

.. literalinclude:: ../../../fastwarc-grpc/examples/node/src/warc.ts
   :language: typescript
   :start-after: // [start-connect]
   :end-before: // [end-connect]

The four loader options must match the flags we gave ``proto-loader-gen-types``. The generated types only describe
what the loader is *told* to produce. If the two disagree, TypeScript promises a string and you get a number at runtime.

``longs: String`` matters most. Fields such as ``content_length`` and ``stream_pos`` are 64-bit integers, and a
JavaScript number is only exact up to 2\ :sup:`53`. Strings are always exact, and you can convert them to ``BigInt`` or
``Number`` when needed. ``enums: String`` gives names like ``'WARC_RECORD_TYPE_RESPONSE'`` instead of ``2``.
``defaults: true`` fills unset fields with their defaults, so we don't have to check for ``undefined`` everywhere.
``oneofs: true`` adds a ``kind`` property naming which member of a ``oneof`` is set, which turns the response handling
below into a plain ``switch``.

The client options raise the maximum incoming message size from 4 MiB to the server's 16 MiB, because a batch of
records can be larger than 4 MiB.


Uploading Without Filling Memory
--------------------------------

``parseWarc`` is an async generator. It takes any ``Readable`` stream, such as a file, stdin or an HTTP response, and
yields records. The first part starts the call and the upload:

.. literalinclude:: ../../../fastwarc-grpc/examples/node/src/warc.ts
   :language: typescript
   :start-after: // [start-parse]
   :end-before: // [end-parse]

``client.parseWarc()`` returns a *duplex* stream: we write requests to it and read responses from it at the same time.
The upload is an async function that we don't ``await`` straight away, so it runs while we read the responses below.

The important line is the ``write`` call. Like every writable stream in Node.js, a gRPC call has a buffer. ``write()``
returns ``false`` when the buffer is full, and the stream emits ``'drain'`` when it has room again. If you ignore the
return value, Node keeps buffering your writes, and with a big archive most of it ends up in memory. So when
``write()`` returns ``false``, we stop reading the file until ``'drain'``. That is all flow control means on the sending
side. We could use ``stream.pipeline()`` to do this for us, but grpc-js's types don't fit it without a cast, and the
explicit loop shows what is going on.

The ``AbortController`` covers the case where the server finishes first. After a fatal error in the archive the server
stops reading, and no ``'drain'`` would ever come. Aborting makes ``once()`` give up instead of waiting forever.

If reading the file fails, the upload cancels the call. A call left open would sit on a parser slot, waiting for bytes
that never come. We also keep the error, so the caller sees "file not found" rather than the ``CANCELLED`` status it
caused.


Turning Events Back Into Records
--------------------------------

The second half reads the responses:

.. literalinclude:: ../../../fastwarc-grpc/examples/node/src/warc.ts
   :language: typescript
   :start-after: // [start-read]
   :end-before: // [end-read]

``for await`` on a gRPC call reads one response message at a time. A ``batch`` is unpacked and each item handled as if
it had arrived alone, so the rest of the code doesn't care whether batching is on.

The ``switch`` rebuilds one record at a time. ``recordStart`` begins it, each ``payloadChunk`` is counted and, if the
caller wants payloads, kept, and ``recordEnd`` yields the finished record. Because of ``oneofs: true``, TypeScript
checks the case labels: a typo like ``'recordStrat'`` is a compile error.

When the server hits a fatal error in the middle of a payload, it sends the error and then a ``record_end`` for the
unfinished record. That is what ``aborted`` is for: we pass the error on and drop the half record.

Flow control on the receiving side comes from how generators work. The generator is paused at ``yield`` until the
caller asks for the next record. While it is paused, ``for await`` doesn't ask grpc-js for another message, so grpc-js
stops reading from the network, the server's send window fills up, and the server stops parsing. A slow consumer slows
down the whole chain, back to the file on disk, without any extra code.

Don't leave out the ``finally`` block. If the caller stops early, with ``break`` or an exception, it is the only code
that still runs. We cancel the call there, so the server frees its parser slot straight away.


Reading Headers
---------------

The URL of a record isn't among the pre-parsed metadata fields. It is in the ``WARC-Target-URI`` header, and headers
arrive as ``Buffer``\ s, not strings, since nothing guarantees that a WARC header is valid UTF-8. A small helper finds
a header by name, whatever its case, and decodes the value:

.. literalinclude:: ../../../fastwarc-grpc/examples/node/src/warc.ts
   :language: typescript
   :start-after: // [start-headers]
   :end-before: // [end-headers]


The Command-Line Tool
---------------------

With the module in place, the CLI is mostly argument handling. Node's built-in ``parseArgs`` is enough, and the options
map directly onto a ``ParseWarcConfig``:

.. literalinclude:: ../../../fastwarc-grpc/examples/node/src/cli.ts
   :language: typescript
   :start-after: // [start-args]
   :end-before: // [end-args]

Without ``--titles`` we don't need payloads, so we tell the server not to send them, which makes the stream far
smaller. With ``--titles`` we need the HTML, so we ask for payloads with ``AUTO_DECODE_ALL``, which decompresses gzip
and Brotli pages.

The main loop prints each record and reports errors:

.. literalinclude:: ../../../fastwarc-grpc/examples/node/src/cli.ts
   :language: typescript
   :start-after: // [start-main]
   :end-before: // [end-main]

Problems with a record come out of the generator as ``error`` events: a recoverable one means a record was skipped,
and a non-recoverable one means the archive is broken from that point on. A non-recoverable error doesn't say where
that point is, so the loop remembers where the last readable record starts and reports that instead. Problems with the
call itself, such as an unreachable server or an expired deadline, are thrown as an exception with a numeric gRPC
status ``code``. ``grpc.status`` maps the number back to a name such as ``UNAVAILABLE``.

The title is taken from the HTML with a regular expression, which is good enough for a summary, and decoded with the
charset the server found in the HTTP headers:

.. literalinclude:: ../../../fastwarc-grpc/examples/node/src/cli.ts
   :language: typescript
   :start-after: // [start-describe]
   :end-before: // [end-describe]

Node's ``TextDecoder`` understands the legacy encodings common in older crawls, such as ``windows-1252`` and
``gb2312``. If the server found no charset, we fall back to UTF-8. That guess is often wrong: pages that only name
their charset in a ``<meta>`` tag come out garbled, which is about a third of the sample. A real tool would look inside
the HTML, as Tika does in the :ref:`Java tutorial <grpc-java-spring>`.


Trying It Out
-------------

The tool takes a file name, or ``-`` for standard input, and three options. ``--server host:port`` sets the server
address (default ``localhost:50061``, or the value of the ``FASTWARC_SERVER`` environment variable). ``--types`` takes a
comma-separated list of record types such as ``response,request``. ``--titles`` adds the title of each page as a last
column, in quotes.

.. code-block:: console

    $ node src/cli.ts --types response --titles ../../../test-data/warcfile.warc.gz
    type      st   content type                length  URL  title
    ...
    response  200  text/html                    33402  http://06.live-radsport.ch/fahrerstatistik_801/Anthony_Ravard.html  ", , Fahrerstatistik"
    response  200  text/html                    36537  http://06.live-radsport.ch/tippspiel/stats_140_petzi.html  "Live-Radsport Tippspiel"
    ...
    response  200  text/html                    15496  http://0900-hovenier.nl/gelderland/oosterbeek/  "Hovenier in Oosterbeek nodig?"
    ...
    16 records in 0.04 s

The columns are the record type, the HTTP status code, the content type of the HTTP body, the content length in bytes
and the target URL. A dash means the record has no value for that column: only HTTP records have a status and a
content type, and a ``warcinfo`` record has no URL. The column names and the last line go to standard error, so a file
or pipe that you send standard output to holds nothing but records.

The sample is a slice of a real Common Crawl file, spam included, so only a few lines are shown.

The input can be ``-``, so the tool also works in a pipe. You can feed it a compressed archive straight from a
download, and the server detects the compression:

.. code-block:: bash

    curl -s https://example.org/crawl/some-file.warc.gz | node src/cli.ts --types response -

When something goes wrong, you get a message and exit code 1:

.. code-block:: console

    $ node src/cli.ts --server localhost:59999 ../../../test-data/warcfile.warc.gz 2>&1 | tail -2
    gRPC UNAVAILABLE: No connection established. Last error: Error: connect ECONNREFUSED 127.0.0.1:59999. ...
    0 records in 0.02 s

    $ echo "not a warc" | node src/cli.ts - 2>&1 | tail -2
    ! stopped at the start of the input: Invalid WARC header
    0 records in 0.02 s


Testing Against the Real Server
-------------------------------

The tests in ``test/warc.test.ts`` use Node's built-in test runner and talk to a real server:

.. code-block:: bash

    FASTWARC_SERVER=localhost:50061 npm test

Most of them check the basics: every compression gives the same 50 records, filters work, payloads arrive intact and
the CLI prints what it should. Two check for mistakes that pass every casual test:

* *Stopping early cancels the call.* The test breaks out of the loop after the first record, 40 times in a row. The
  server has 32 parser slots by default, so without the cancel in ``finally``, the 33rd round fails with
  ``RESOURCE_EXHAUSTED``.
* *A slow reader slows down the upload.* The test streams a 39 MiB archive and reads the first 1,500 records slowly. A
  correct client has only read part of the file by then. Without the ``'drain'`` handling, the whole file has already
  been read and the test fails.

We checked both by removing the code they protect and watching them fail. A mock server would accept any amount of
data and never run out of slots, so neither bug would show up against one.


Where to Go From Here
---------------------

* **ParseArchive for small inputs.** For a single record or a small file, ``client.parseArchive({config, archive},
  callback)`` is simpler: one request, one response.
* **Deadlines.** ``parseWarc`` accepts a ``deadline`` option, which the CLI leaves unset. A long-running service
  should set one, because a call that hangs keeps its slot on the server.
* **Retries.** A call that fails with ``RESOURCE_EXHAUSTED`` or ``UNAVAILABLE`` can be tried again after a pause,
  provided you can read the input again from the start. A file can be reopened. Standard input can't.
