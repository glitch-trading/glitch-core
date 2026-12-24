FROM docker.io/library/python:3.12-slim-bookworm@sha256:44cf1793efa7c7a476bb0f2cff81443f4a072c90c1cb127e2924933daa3e8c64 AS python-runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends libseccomp2 \
    && rm -rf /var/lib/apt/lists/*

FROM python-runtime
COPY python/src/glitch/sandbox/_container.py python/src/glitch/sandbox/_protocol.py /app/runner/
COPY python/src/glitch/sandbox/_events.py python/src/glitch/sandbox/_indicators.py /app/glitch/sandbox/
COPY python/src/glitch/sandbox/_worker.py /app/worker.py
COPY python/src/glitch/techniques/_inputs.py /app/glitch/techniques/_inputs.py
RUN install -d -o 10001 -g 10001 -m 0700 /run/glitch-runner \
    && touch /run/glitch-runner/.volume-init
USER 10001:10001
WORKDIR /app
ENTRYPOINT ["/usr/local/bin/python3", "-I", "-S", "-B", "-c", "import sys; sys.path.insert(0, '/app'); from runner._container import main; main()"]
