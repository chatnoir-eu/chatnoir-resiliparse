.. _grpc-manual:

FastWARC gRPC Service
=====================

FastWARC is written in Rust and has Python bindings. If you work in either language, use the library directly. For
anything else, such as Java, JavaScript, Go or C#, there is ``fastwarc-grpc``: a server that wraps the same parser in a
`gRPC <https://grpc.io>`__ service. Any language with a gRPC library can send it archive bytes and get parsed records
back.

This page explains how the service works and what a client has to get right. Three tutorials at the end build complete,
tested clients. You don't need to know gRPC already. If you have used a REST API and know roughly what a WARC record
looks like, you can follow along.


Running the Server
------------------

The server is a single binary called ``fastwarc-grpc``. Building it needs a Rust toolchain and the protobuf compiler
``protoc`` (``apt install protobuf-compiler`` on Debian and Ubuntu, ``brew install protobuf`` on macOS). Clone the
repository and build the server from there. The tutorials need the clone anyway, for the proto files and the sample
archives in ``test-data``:

.. code-block:: bash

    git clone https://github.com/chatnoir-eu/chatnoir-resiliparse.git
    cd chatnoir-resiliparse
    cargo build --release -p fastwarc-grpc
    ./target/release/fastwarc-grpc

The server is also published on `crates.io <https://crates.io/crates/fastwarc-grpc>`__. If you only want the binary,
``cargo install fastwarc-grpc`` builds it and puts it in ``~/.cargo/bin``. In that case, run ``fastwarc-grpc`` wherever
the tutorials say ``./target/release/fastwarc-grpc``.

When it starts, the server prints one line saying where it listens::

    fastwarc-grpc listening on [::]:50061 (http2 stream 16 MiB, connection 32 MiB, local files disabled)

It is configured through environment variables:

.. list-table::
   :header-rows: 1
   :widths: 35 65
   :class: wrap-cells

   * - Variable
     - Meaning
   * - ``FASTWARC_GRPC_ADDR``
     - Listen address. Defaults to ``[::]:50061``, which needs IPv6. On a host without it, as in some containers, the
       server stops with "Address family not supported by protocol", and ``0.0.0.0:50061`` is the address to use. Also
       takes a Unix socket as ``unix:///run/fastwarc.sock`` or a plain absolute path.
   * - ``FASTWARC_GRPC_MAX_CONCURRENT_PARSERS``
     - How many archives may be parsed at once. Defaults to 32. Calls beyond the limit fail straight away with
       ``RESOURCE_EXHAUSTED``. They are not queued.
   * - ``FASTWARC_GRPC_ALLOW_LOCAL_FILES``
     - Set to ``1`` to let clients name a file on the server instead of uploading it. See `Reading Files on the
       Server`_.
   * - ``FASTWARC_GRPC_LOCAL_FILE_ROOT``
     - The only directory such files may come from. Required when local files are allowed.
   * - ``FASTWARC_HTTP2_STREAM_WINDOW``, ``FASTWARC_HTTP2_CONNECTION_WINDOW``
     - HTTP/2 flow-control windows in bytes, per call and per connection: how much data the server accepts before the
       sender has to wait. They default to 16 MiB and 32 MiB, the two sizes in the startup line. Values below 65,535
       are ignored.

The server shuts down cleanly on ``SIGINT`` or ``SIGTERM``. It has no TLS and no authentication, so run it on a
private network, on a Unix socket, or behind a proxy that adds both.

It also implements the standard gRPC health service, ``grpc.health.v1.Health``, which reports ``SERVING`` for the empty
service name and for ``fastwarc.v1.WarcService``. Load balancers and orchestrators can use it for liveness and readiness
probes. For example, Kubernetes can probe it with its built-in gRPC probe type.


Saying Hello With grpcurl
-------------------------

Before writing any code, try the server with `grpcurl <https://github.com/fullstorydev/grpcurl>`__, which is to gRPC
what ``curl`` is to HTTP. The server supports *reflection*, so grpcurl can ask it which services exist without being
given the ``.proto`` files:

.. code-block:: console

    $ grpcurl -plaintext localhost:50061 list
    fastwarc.v1.WarcService
    grpc.health.v1.Health
    grpc.reflection.v1.ServerReflection
    $ grpcurl -plaintext localhost:50061 grpc.health.v1.Health/Check
    {
      "status": "SERVING"
    }

``-plaintext`` is needed because the server doesn't use TLS. The second command calls the health service, the same
call a readiness probe makes.

The service has two calls, ``ParseArchive`` and ``ParseWarc``. ``ParseArchive`` is the simpler one: it takes a whole
archive in a single message. grpcurl speaks JSON, where binary fields are Base64, so we encode the file first. To keep
the output short, we ask for response records only and leave out headers and payloads. Run this from the root of the
repository clone:

.. code-block:: bash

    # "base64 | tr" works with both the GNU base64 on Linux and the one on macOS
    printf '{"config": {"recordTypes": ["WARC_RECORD_TYPE_RESPONSE"],
                        "includeHeaders": false, "includePayload": false},
             "archive": "%s"}' "$(base64 < test-data/warcfile.warc.gz | tr -d '\n')" \
      | grpcurl -plaintext -d @ localhost:50061 fastwarc.v1.WarcService/ParseArchive

.. code-block:: json

    {
      "records": [
        {
          "metadata": {
            "recordType": "WARC_RECORD_TYPE_RESPONSE",
            "contentLength": "36331",
            "streamPos": "940",
            "isHttp": true,
            "httpParsed": true,
            "httpContentType": "text/html",
            "recordId": "\u003curn:uuid:c4c112a5-3503-4483-abf8-51a0dd86dd53\u003e",
            "recordDate": "2020-08-08T17:27:41Z"
          }
        }
      ]
    }

The real output continues with 15 more records. grpcurl writes ``<`` and ``>`` inside strings as ``\u003c`` and
``\u003e``, which is the same text. The server detected the gzip compression by itself, and it does the same for
Zstandard and LZ4. It parsed the HTTP response inside the record, which is where ``httpContentType`` comes from. And
``streamPos`` is 940, a position in the *compressed* bytes we sent, so you can later seek straight to this record in the
original file.

grpcurl leaves out fields that hold their default value, such as ``false``, ``0`` and empty strings. Add
``-emit-defaults`` to see every field.

With headers included, their names and values also come out as Base64. That is on purpose. WARC files are full of
headers that aren't valid UTF-8, and FastWARC gives you exactly the bytes that were stored. So headers are ``bytes``
rather than ``string``, and decoding them is up to the client. The tutorials show how.


Two Ways to Parse
-----------------

Which call to use depends on size.

``ParseArchive`` is a plain request and response: you send the whole archive and get back every record with its full
payload. There is no stream to manage, but everything has to fit in one gRPC message. The server accepts up to 16 MiB
and fails with ``RESOURCE_EXHAUSTED`` if the decoded response would be larger than that. Many gRPC clients also refuse
messages over 4 MiB unless you raise their limit. See :ref:`how to raise either limit <grpc-message-size>`. Use it for
single records, test fixtures and small files.

A problem with one record doesn't fail the call. It comes back inside the response, in an ``errors`` list next to
``records``, and the call still finishes with status ``OK``. So check ``errors`` instead of waiting for a gRPC error.
The entries follow the same rules as on the stream, which `When Things Go Wrong`_ explains. A request that sets
``archive_path`` fails with ``INVALID_ARGUMENT``, because ``ParseArchive`` never reads files on the server.

``ParseWarc`` streams in both directions at once. You upload the archive in chunks while the server sends records back
as soon as it has parsed them. Memory use stays flat however large the archive is, and results start arriving before
the upload has finished. A Common Crawl WARC file is about 1 GiB compressed, so this is the call for real work, and the
one the tutorials use.


How a ParseWarc Stream Works
----------------------------

Here is a whole call for a small archive with two records. The two directions overlap: results for the first record
come back while the client is still uploading.

.. mermaid::

    sequenceDiagram
        participant C as Client
        participant S as fastwarc-grpc
        C->>S: config
        C->>S: chunk (bytes 0 to 256 KiB)
        C->>S: chunk
        S-->>C: record_start (record 1)
        C->>S: chunk
        S-->>C: payload_chunk
        S-->>C: payload_chunk
        S-->>C: record_end
        C->>S: last chunk
        C->>S: half-close (no more data)
        S-->>C: record_start (record 2)
        S-->>C: payload_chunk
        S-->>C: record_end
        S-->>C: stream ends with status OK

What You Send
^^^^^^^^^^^^^

The first message must carry a ``config``. Every message after that carries a ``chunk`` of archive bytes. The server
joins the chunks in order, and it doesn't matter if a record or a gzip member is split across two. Each gRPC message
must fit within 16 MiB in the stock build, including the protobuf overhead. See :ref:`grpc-message-size`. When the
archive is complete, you close your side of the stream, which gRPC calls a *half-close*. Sending a second config, or
a chunk before the config, fails the call with ``INVALID_ARGUMENT``.

What You Get Back
^^^^^^^^^^^^^^^^^

A record can be far bigger than a sensible message, so it arrives as a short sequence of events:

``record_start``
    Opens a record and carries its metadata: the record type, the WARC headers, the HTTP status line and headers for
    HTTP records, the content length, and some ready-parsed fields such as ``record_id``, ``record_date``,
    ``http_content_type`` and ``http_charset``.

``payload_chunk`` (zero or more)
    A slice of the record body, with its ``offset`` into the body. Each is at most 64 KiB by default
    (``payload_chunk_size``).

``record_end``
    Closes the record and says how many payload bytes were sent.

To watch a stream, send one with grpcurl. It reads the request messages as JSON objects from standard input, here the
config and then the whole of ``test-data/warcfile.warc.gz`` as a single chunk. We ask for response records only and a
payload chunk size of 16 KiB:

.. code-block:: bash

    { printf '{"config": {"recordTypes": ["WARC_RECORD_TYPE_RESPONSE"], "payloadChunkSize": 16384}}\n'
      printf '{"chunk": "%s"}\n' "$(base64 < test-data/warcfile.warc.gz | tr -d '\n')"
    } | grpcurl -plaintext -d @ localhost:50061 fastwarc.v1.WarcService/ParseWarc

grpcurl prints one JSON object per event. Shortened to one line each, with headers and ``data`` left out, the output
starts like this:

.. code-block:: text

    recordStart   recordType=RESPONSE contentLength=36331 streamPos=940 httpContentType=text/html
    payloadChunk  offset=0
    payloadChunk  offset=16384
    payloadChunk  offset=32768
    recordEnd     payloadLength=36331
    recordStart   recordType=RESPONSE contentLength=104567 streamPos=12685 httpContentType=text/html
    ...

Events for different records never interleave, so a client only has to track one record at a time. If you set
``response_batch_size``, several events are packed into one ``batch`` message. The order stays the same, so the client
unpacks the batch and handles each item as if it had arrived on its own. Batching pays off when there are many small
records.

.. _grpc-errors:

When Things Go Wrong
^^^^^^^^^^^^^^^^^^^^

Web archives are messy, so the service keeps problems with *a record* apart from problems with *the call*:

.. list-table::
   :header-rows: 1
   :widths: 24 46 30
   :class: wrap-cells

   * - What you see
     - What it means
     - What to do
   * - ``record_error`` with ``recoverable: true``
     - One record was bad, typically a broken HTTP header inside a well-formed WARC record. The server skipped it, and
       ``stream_pos`` says where it starts.
     - Log it. The stream goes on with the next record.
   * - ``record_error`` with ``recoverable: false``
     - The archive is broken from here on: a damaged record header, a file that isn't a WARC at all, or input that
       ends in the middle of a record's payload. Nothing after this point can be trusted.
     - Stop. The server ends the stream right after the error, with status ``OK``.
   * - A gRPC status error
     - The call as a whole failed: the server was unreachable (``UNAVAILABLE``), the client broke the protocol
       (``INVALID_ARGUMENT``), all parser slots were busy (``RESOURCE_EXHAUSTED``), the client asked for a file it may
       not read (``PERMISSION_DENIED``), the deadline passed (``DEADLINE_EXCEEDED``), or the call was cancelled
       (``CANCELLED``).
     - Your gRPC library reports it as a failed call, usually through an exception or an error callback, not as a
       message on the stream.

A non-recoverable error doesn't always say where the damage is. If it happens in the middle of a payload, it carries
that record's ``stream_pos``, and a ``record_end`` for the unfinished record follows it, so the client can clean up.
When it is the record structure that broke, the error has no position: its ``stream_pos`` is 0, wherever in the
archive the damage is. To report where an archive breaks, remember the ``stream_pos`` of the last record you received,
as the tutorials do. grpcurl doesn't show ``recoverable: false`` at all, because ``false`` is a default value.

An archive can also *end* too early, for example because a download was cut short. If it ends inside a record's
payload, the server sends a non-recoverable ``record_error`` such as "input ended 35588 bytes before the end of the
record".

The server only notices this while it reads the payload, so three cases still pass without an error:

* With ``include_payload: false`` the server skips the body and reports the length the record claims, so a cut-off
  record looks complete. If you need the check but not the bytes, keep payloads on and discard them in your client.
* If the archive ends inside a record's *header* block, the record arrives with the headers that were there.
* With ``decode_http_payload: AUTO_DECODE_ALL``, a cut-off body that is gzip-encoded ends early without an error. The
  default setting doesn't touch content encodings and reports the missing bytes.

A record whose ``WARC-Type`` header is missing is left out without an error as well.

Back-Pressure
^^^^^^^^^^^^^

gRPC streams have flow control built in. If your client reads slowly, the server pauses parsing until it catches up.
If the server is busy, your uploads wait until it has room. You only get this if you work *with* your gRPC library:
wait until the request stream is ready before writing more, and finish with one record before asking for the next.
Each tutorial shows how to do both in its language. A client that pushes the whole archive into the stream at once
works on a small test file and runs out of memory on a real one.

.. figure:: grpc/img/parsewarc-backpressure.svg
   :alt: Archive chunks travel to the server while record events travel back. When the client stops reading, the
         server pauses and the upload stops. When the client reads again, both resume.
   :width: 100%

   A slow client slows the whole call down, in both directions.

Concurrency and Stuck Clients
^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

Each running call holds one of the server's parser slots until it finishes. The server has no idle timeout, so a
client that opens a stream and then goes quiet keeps its slot. Give your calls a deadline, and cancel the call if your
own input fails. When all slots are taken, new calls fail immediately with ``RESOURCE_EXHAUSTED``. Retry those with a
backoff.


Configuration
-------------

Both calls take the same ``ParseWarcConfig``. Every field has a default, so an empty config (``{}``) parses everything.
These are the options you'll use most:

.. list-table::
   :header-rows: 1
   :widths: 30 70
   :class: wrap-cells

   * - Field
     - What it does
   * - ``record_types``
     - Only return these WARC record types, for example ``WARC_RECORD_TYPE_RESPONSE``. Empty means all types. Other
       records are skipped before any HTTP parsing, so they never produce errors.
   * - ``filters``
     - Built-in checks that must all match, such as ``BUILTIN_FILTER_IS_HTTP`` or
       ``BUILTIN_FILTER_HAS_PAYLOAD_DIGEST``. Anything more specific has to happen in your client.
   * - ``min_content_length``, ``max_content_length``
     - Skip records whose body is smaller than the minimum or larger than the maximum, in bytes.
   * - ``parse_http``
     - Parse the HTTP headers of HTTP records. On by default. Turn it off to get the raw HTTP message as the payload.
   * - ``decode_http_payload``
     - Undo HTTP encodings. The default only undoes chunked transfer encoding. ``AUTO_DECODE_ALL`` also removes gzip,
       deflate, Brotli and zstd content encoding, which is what you want for reading text. ``AUTO_DECODE_NONE`` gives
       you the body exactly as stored.
   * - ``include_headers``, ``include_payload``
     - Leave out the header blocks or the body. If you only need metadata, turn both off.
   * - ``verify_digests``
     - Skip records with a missing or wrong ``WARC-Block-Digest``.
   * - ``quirks_mode``
     - Accept the slightly broken headers found in some older crawls, such as ClueWeb.
   * - ``payload_chunk_size``
     - Maximum bytes per ``payload_chunk``. Default 64 KiB, limit 8 MiB.
   * - ``response_batch_size``
     - Pack this many events into one ``batch`` message. Default 0, meaning no batching.

The proto file, ``fastwarc-grpc/proto/fastwarc/v1/warc_service.proto``, documents every field, including the few not
listed here.

.. _grpc-message-size:

Changing the Message Size Limit
^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

The server's 16 MiB limit is set at build time. To raise it, change ``MAX_MESSAGE_SIZE`` in
``fastwarc-grpc/src/transport.rs`` (for example, to ``32 * 1024 * 1024`` for 32 MiB), rebuild with
``cargo build --release -p fastwarc-grpc``, and restart the server with the new binary. This raises the server's limit
in both directions and the response budget for ``ParseArchive``. The HTTP/2 window settings control how much data
can be in flight at once. The message size limit applies to each gRPC message.

If the client needs to receive larger replies, raise its receive limit too. The examples use
``grpc.max_receive_message_length`` in Node.js, ``grpc.MaxCallRecvMsgSize`` in Go, and
``spring.grpc.client.channel.fastwarc.inbound.message.max-size`` in Spring Boot. With grpcurl, use
``-max-msg-sz 33554432`` to receive replies up to 32 MiB.

For large archives, use ``ParseWarc`` and keep the messages small. Split uploads into smaller chunks. For replies,
lower ``payload_chunk_size``, or lower ``response_batch_size`` if several events are being packed into one message.


Reading Files on the Server
---------------------------

If the archive is already on the machine running the service, uploading it only copies bytes over loopback. Start the
server with local files enabled and a root directory instead:

.. code-block:: bash

    FASTWARC_GRPC_ALLOW_LOCAL_FILES=1 FASTWARC_GRPC_LOCAL_FILE_ROOT=/data/warcs ./target/release/fastwarc-grpc

A client then sets ``archive_path`` in its ``ParseWarc`` config, relative to the root or as an absolute path inside
it. The server opens the file itself, so the client sends the config and nothing else, and can close its side straight
away. Paths that leave the root, through ``..`` or a symlink, fail with ``PERMISSION_DENIED``. A file that doesn't
exist is not a failed call: the stream holds a single non-recoverable ``record_error`` and ends with status ``OK``.
Only enable this if every client may read everything under the root. ``ParseArchive`` never reads local files.


Generating Client Code
----------------------

gRPC client code is generated from the service's two ``.proto`` files in ``fastwarc-grpc/proto/``:
``fastwarc/v1/warc.proto`` describes records and headers, and ``fastwarc/v1/warc_service.proto`` the service and its
messages. Most languages have a build plugin that runs the protobuf compiler for you. The tutorials point it straight
at the repository's ``proto`` directory, so the client always matches the server. If you copy the files instead, copy
both and keep the ``fastwarc/v1/`` directories, because one imports the other by that path.

The proto files set no language-specific options such as ``java_package`` or ``go_package``. Generated Java classes
therefore land in the package ``fastwarc.v1``, and other languages use their own defaults.


Tutorials
---------

.. toctree::
   :hidden:

   grpc/java-spring
   grpc/node
   grpc/go

Each tutorial builds a small, complete client and explains every part of it. The code lives in the repository under
``fastwarc-grpc/examples``, and every listing in the tutorials is taken from those files. Each example comes with tests
that run against a live server.

:doc:`grpc/java-spring`
    A Spring Boot service that accepts a WARC upload, streams it through ``ParseWarc``, extracts the text of each page
    with Apache Tika, detects its language with Apache OpenNLP, and returns the results as JSON lines.

:doc:`grpc/node`
    A TypeScript command-line tool that streams a WARC file from disk and prints a summary of each record, with
    back-pressure in both directions.

:doc:`grpc/go`
    A Go program that builds a CDXJ index of a WARC file, the lookup format replay tools use, from record metadata
    alone.
