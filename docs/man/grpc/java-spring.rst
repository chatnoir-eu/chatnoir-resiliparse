.. _grpc-java-spring:

Tutorial: A Text Pipeline in Java and Spring Boot
=================================================

In this tutorial we build a small Spring Boot service that turns web archives into usable text. You ``POST`` it a WARC
file. It streams the file through FastWARC's ``ParseWarc`` call, passes each web page to `Apache Tika
<https://tika.apache.org>`__ to extract the text, asks `Apache OpenNLP <https://opennlp.apache.org>`__ which language
the text is in, and sends back one line of JSON per page while the upload is still running.

Nothing in this pipeline holds the whole archive in memory, and a slow analysis step slows down the parsing instead of
letting records pile up:

.. mermaid::

    flowchart TD
        U([curl]) -- "WARC upload" --> W["AnalyzeController and<br/>WarcRecordStream"]
        W -- "one JSON line<br/>per page" --> U
        W -- "archive chunks" --> S[(fastwarc-grpc)]
        S -- "record events" --> W
        W -- "one record<br/>at a time" --> T["Tika: text<br/>OpenNLP: language"]
        T -. "a slow analysis<br/>pauses reading" .-> W

The dotted arrow is what holds the pipeline together. While Tika and OpenNLP work on one page, we don't ask the server
for the next record, and gRPC's flow control carries that pause back to the upload.

The tutorial builds on :ref:`grpc-manual`, which explains the ``record_start``, ``payload_chunk`` and ``record_end``
events used below, so read that page first. The finished project is in ``fastwarc-grpc/examples/java-spring``, and
every listing here is taken from it.

.. contents:: On this page
   :local:
   :depth: 1


What You Need
-------------

* JDK 21 or newer. You don't need to install Maven: the example contains the Maven Wrapper, so ``./mvnw`` downloads
  Maven 3.9.16, the version we tested with, the first time you run it.
* A running ``fastwarc-grpc`` server on ``localhost:50061``, see :ref:`grpc-manual`.
* A clone of the Resiliparse repository. The example compiles the proto files from it and uses its sample archives in
  the tests.

We use Spring Boot 4.2 (its gRPC client support is built in), Tika 4.2 and OpenNLP 3.0.


Generating the gRPC Classes
---------------------------

The gRPC client classes are generated from the ``.proto`` files at build time. Spring Boot's parent POM already
configures the `protobuf-maven-plugin <https://ascopes.github.io/protobuf-maven-plugin/>`__ with matching versions of
``protoc`` and the gRPC Java generator. We only add where the proto files are:

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/pom.xml
   :language: xml
   :start-at: <plugin>
   :end-at: </plugin>
   :dedent: 6

Because this points at the repository's own ``proto`` directory, a change to the service shows up as a compile error
rather than a failure at runtime. If your client lives outside the repository, copy ``fastwarc-grpc/proto`` into it and
point ``sourceDirectory`` there.

The other dependencies are ``spring-boot-starter-webmvc``, ``spring-boot-starter-grpc-client``,
``tika-parsers-standard-package`` and ``opennlp-tools``. The OpenNLP language model is on Maven Central as well
(``opennlp-models-langdetect``), so there is nothing to download by hand.

After ``./mvnw generate-sources``, the generated classes are in ``target/generated-sources/protobuf``, in the package
``fastwarc.v1``. ``WarcServiceGrpc`` holds the client stubs, ``WarcServiceOuterClass`` the request and response
messages, and ``Warc`` the record metadata.


Connecting to the Server
------------------------

Spring Boot manages gRPC channels for us. A channel is a long-lived connection to one server. We call ours
``fastwarc``:

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/src/main/resources/application.yaml
   :language: yaml
   :start-after: # [start-channel]
   :end-before: # [end-channel]

``static://`` means "connect to exactly this host and port" rather than looking the name up in a service registry. We
also raise the maximum response size: gRPC Java rejects messages over 4 MiB by default, and a batch of records with
payloads can be bigger. 16 MiB matches the server's own limit.

Then we ask Spring for a stub on that channel:

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/src/main/java/org/example/warcpipeline/WarcPipelineApplication.java
   :language: java
   :start-after: // [start-app]
   :end-before: // [end-app]

The ``@ImportGrpcClients`` annotation on the application class is part of Spring Boot's gRPC support and creates beans
for generated client stubs. ``target = "fastwarc"`` says which channel from ``application.yaml`` the stubs use, and
``types`` lists which stubs to create, here only ``WarcServiceStub``. After that the stub can be injected like any other
bean, which is how ``WarcRecordStream`` receives it through its constructor.

``WarcServiceStub`` is the asynchronous stub. The classic blocking stub would be simpler, but it can't stream in both
directions, and ``ParseWarc`` needs that. The generated code also contains a newer blocking stub that can
(``WarcServiceBlockingV2Stub``), but gRPC Java still marks its streaming calls as experimental. The asynchronous stub
is stable, and it shows exactly where flow control happens.


Choosing What to Parse
----------------------

The first message of a ``ParseWarc`` call is the config, so we start there. We only want web pages, so we tell the
server to drop everything else. ``record_types`` keeps only records of type ``response``. The built-in filter
``BUILTIN_FILTER_IS_HTTP`` additionally keeps only records whose content is an HTTP message, which leaves out
``response`` records for other protocols such as DNS or FTP. When you list several filters, a record has to pass all
of them.

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/src/main/java/org/example/warcpipeline/AnalyzeController.java
   :language: java
   :start-after: // [start-config]
   :end-before: // [end-config]
   :dedent: 4

A typical crawl archive has a request and a metadata record for every response, so filtering on the server removes
two thirds of the records. ``AUTO_DECODE_ALL`` matters as well. Many pages are stored gzip- or Brotli-compressed, the
way the web server sent them, and Tika needs the decompressed HTML. ``response_batch_size`` packs up to 64 events into
one gRPC message, which is cheaper when most pages are small.


Talking to ParseWarc
--------------------

All the gRPC code is in one class, ``WarcRecordStream``. From the outside it is a single blocking method: give it an
``InputStream`` and a listener, and it calls the listener once per record.

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/src/main/java/org/example/warcpipeline/WarcRecordStream.java
   :language: java
   :start-after: // [start-parse]
   :end-before: // [end-parse]
   :dedent: 4

Inside, it is asynchronous. ``stub.parseWarc(call)`` starts the call and returns at once. From then on, gRPC calls our
``Call`` object whenever a response arrives, while we send the requests ourselves. ``withDeadlineAfter`` puts a time
limit on the whole call, so a stalled call can't hold a server parser slot forever.

Sending the Archive
^^^^^^^^^^^^^^^^^^^

``Call`` implements ``ClientResponseObserver``, a response observer with one extra method. ``beforeStart`` runs before
the call goes out and gives us the request stream:

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/src/main/java/org/example/warcpipeline/WarcRecordStream.java
   :language: java
   :start-after: // [start-before-start]
   :end-before: // [end-before-start]
   :dedent: 8

Besides sending messages with ``onNext``, the request stream can tell us whether it is ready for more (``isReady()``)
and call a handler when it becomes ready again. This is gRPC's flow control, and nothing forces you to use it. If you
call ``onNext`` without checking, gRPC buffers every message in memory until the network can take it. With a small
test file you won't notice. With a gigabyte archive and a busy server, the whole archive ends up on your heap.

So the upload loop waits until the stream is ready before every chunk:

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/src/main/java/org/example/warcpipeline/WarcRecordStream.java
   :language: java
   :start-after: // [start-upload]
   :end-before: // [end-upload]
   :dedent: 8

* The config goes first, in its own message. Everything after it is a ``chunk``. The chunk size doesn't matter to the
  server. 256 KiB is a reasonable balance between the number of messages and their size.
* ``awaitReady`` also stops waiting when the call is already over. If the server rejects the archive halfway through,
  there is no point uploading the rest. The 100 ms timeout on its ``wait`` is only a safety net. The ready handler
  normally wakes the thread long before that.
* If *we* fail to read the input, we cancel the call with ``requests.cancel(...)``. Otherwise the server would wait for
  the rest of the archive and hold a parser slot until the deadline.
* ``onCompleted()`` at the end is the half-close. It tells the server the archive is complete. The response side stays
  open until the server has sent its last record.

The upload runs on the thread that called ``parse``. Here that is a thread of Spring MVC's asynchronous task executor,
which runs every ``StreamingResponseBody``. gRPC's own threads only run the short ready handler, which wakes that
thread up.

Receiving Records
^^^^^^^^^^^^^^^^^

On the response side, gRPC calls ``onNext`` once per message. We asked for batching, so a message is either one event
or a ``batch``. We unpack batches first and then handle each event the same way:

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/src/main/java/org/example/warcpipeline/WarcRecordStream.java
   :language: java
   :start-after: // [start-on-next]
   :end-before: // [end-on-next]
   :dedent: 8

``record_start`` opens a record and keeps its metadata, ``payload_chunk`` adds to a buffer, and ``record_end`` turns
the lot into a ``WarcRecord`` and passes it on. The ``aborted`` flag is there for a non-recoverable error *inside* a
record. The server still sends a ``record_end`` to close such a record, and we don't want to pass the half record on as
if it were complete.

This is also where back-pressure comes from. The listener runs inside ``onNext``, and gRPC Java doesn't ask the server
for the next message until ``onNext`` returns. If Tika spends a second on a large PDF, the stream pauses for a second:
messages fill the HTTP/2 window, the server stops sending, and then it stops parsing. Memory stays flat however slow the
analysis is. Handing records to another thread pool with an unbounded queue would break that, so don't.

We also cap how much of each payload we keep (``max-payload-bytes``, 8 MiB by default). WARC files contain videos and
disk images too, and there is no point feeding 2 GiB of video to a text extractor. The cap only saves memory: the
server still sends the whole body. To skip large records before they are sent, set ``max_content_length`` in the
config.

Reading Headers
^^^^^^^^^^^^^^^

Some information has to come from the header blocks, such as the page URL in ``WARC-Target-URI``. Header names and
values are raw ``bytes``, because WARC headers aren't guaranteed to be valid UTF-8, so we decode them ourselves:

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/src/main/java/org/example/warcpipeline/WarcRecord.java
   :language: java
   :start-after: // [start-header-lookup]
   :end-before: // [end-header-lookup]
   :dedent: 4


Extracting Text and Language
----------------------------

From here on it is plain Java. ``TextAnalyzer`` loads the OpenNLP language model from the classpath once, at startup:

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/src/main/java/org/example/warcpipeline/TextAnalyzer.java
   :language: java
   :start-after: // [start-models]
   :end-before: // [end-models]
   :dedent: 4

``analyze`` then runs once for every page:

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/src/main/java/org/example/warcpipeline/TextAnalyzer.java
   :language: java
   :start-after: // [start-analyze]
   :end-before: // [end-analyze]
   :dedent: 4

First, Tika extracts the text. We pass the content type and charset from the HTTP headers as a *hint*. Tika still
checks the bytes itself, but the hint helps with older encodings such as ``windows-1252`` that are hard to guess.
Second, OpenNLP detects the language from the first 10,000 characters and returns an ISO 639-3 code such as ``eng``,
``deu`` or ``nld``, with a confidence.

The detector is the ``ThreadSafe...`` variant, because different uploads run on different threads.


Streaming the Results
---------------------

The REST endpoint ties it together:

.. literalinclude:: ../../../fastwarc-grpc/examples/java-spring/src/main/java/org/example/warcpipeline/AnalyzeController.java
   :language: java
   :start-after: // [start-endpoint]
   :end-before: // [end-endpoint]
   :dedent: 4

``StreamingResponseBody`` lets us write the response while the request is still being read. We write one JSON object
per line (`NDJSON <https://github.com/ndjson/ndjson-spec>`__) and flush after each, so the client sees the first pages
almost as soon as the upload starts.

``StreamingResponseBody`` also changes how long the request may run. Spring MVC handles every such response as an
asynchronous request, and gives it a time limit. On Tomcat the default is 30 seconds, after which the response is
closed with HTTP 200 and no error line, so the client would receive fewer pages than the archive holds.
``application.yaml`` therefore sets ``spring.mvc.async.request-timeout`` to the same value as
``warc-pipeline.call-timeout``, 30 minutes.

Errors end up in three places. A page Tika can't read becomes an error line, and the stream moves on. A
``record_error`` from the server also becomes an error line, and if it wasn't recoverable, the server ends the stream
after it. A failure of the gRPC call itself is thrown from ``parse`` as a ``StatusRuntimeException``. By then we have
already sent HTTP 200 and possibly hundreds of lines, so all we can do is write a final error line. Clients of this
service have to check the last line. That is the price of streaming.


Trying It Out
-------------

Start the server in one terminal and the application in another:

.. code-block:: bash

    # in the repository root
    ./target/release/fastwarc-grpc

    # in fastwarc-grpc/examples/java-spring
    ./mvnw spring-boot:run

Then send it one of the sample archives. Two of the lines that come back:

.. code-block:: console
   :class: wrap-lines

    $ curl -s -H 'Content-Type: application/octet-stream' \
        --data-binary @../../../test-data/warcfile.warc.gz localhost:8080/analyze
    {"uri":"http://0900-hovenier.nl/gelderland/oosterbeek/","httpStatus":200,"contentType":"text/html; charset=UTF-8","title":"Hovenier in Oosterbeek nodig?","language":"nld","languageConfidence":0.9995652974050317,"characters":1306,"truncated":false}
    {"uri":"http://06.live-radsport.ch/fahrerstatistik_801/Anthony_Ravard.html","httpStatus":200,"contentType":"application/xhtml+xml; charset=windows-1252","title":", , Fahrerstatistik","language":"deu","languageConfidence":0.9511542214688385,"characters":2333,"truncated":false}

There are 16 lines, one per HTTP response in the archive. The sample is a slice of a real Common Crawl archive, so
expect some spam. OpenNLP recognises the Dutch and the German page, and Tika detected that the German page is in
``windows-1252``, which its HTTP headers don't say. Language detection is a statistical guess, though: one of the
Chinese spam pages comes out as ``eng``.

If the server isn't running, you get a single error line instead:

.. code-block:: console

    {"error":"gRPC UNAVAILABLE: io exception","recoverable":false}

Large archives work the same way. A 39 MiB archive with 4,800 pages (the sample repeated 300 times) went through a JVM
started with ``-Xmx512m`` without trouble. It took a little under 40 seconds on a four-core virtual machine, and every
page produced one output line.


Testing Against the Real Server
-------------------------------

The tests in ``src/test`` start the application on a random port, post the sample archives to it and check the
results. They use a real ``fastwarc-grpc`` server, not a mock, so they are integration tests (``*IT``) and run with
``./mvnw verify``:

.. code-block:: bash

    # server running on localhost:50061, or set FASTWARC_TARGET=static://host:port
    ./mvnw verify

One test sends the same archive uncompressed and compressed with gzip, Zstandard and LZ4, and expects the same 16 pages
each time. Another checks that the Dutch and German pages are detected correctly. A third sends something that isn't a
WARC file and expects a single non-recoverable error line.


Where to Go From Here
---------------------

* **Retries.** ``RESOURCE_EXHAUSTED`` means all parser slots are taken, and ``UNAVAILABLE`` usually means the server is
  restarting. Both are worth retrying with a backoff, but only before you have started writing the response.
* **TLS.** Put the server behind a TLS-terminating proxy and set an SSL bundle on the channel
  (``spring.grpc.client.channel.fastwarc.ssl.bundle``).
* **More analysis.** OpenNLP publishes sentence and tokeniser models for many languages
  (``opennlp-models-sentdetect-en`` and so on). Add them and choose one by the detected language.
* **Files on the server.** If the archives are on the gRPC server's machine, enable local files there and set
  ``archive_path`` in the config instead of uploading.
