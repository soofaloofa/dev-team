# dev-team container image. Multi-stage: build the static-ish release binary, ship it on a
# slim non-root runtime. State lives in /home/devteam/.dev-team (mount a volume there).
#   docker build -t dev-team .
#   docker run --rm -v dev-team-home:/home/devteam/.dev-team -v "$PWD":/work dev-team run "hello"
# AWS credentials come from the container's own role (ECS task role / EC2 instance profile via
# the default credential chain) or from AWS_* environment variables; never bake them in.
FROM rust:1.90-slim-bookworm AS build
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends build-essential pkg-config ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src ./src
COPY skills ./skills
COPY workflows ./workflows
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git openssh-client tini \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 1000 --create-home --shell /usr/sbin/nologin devteam \
    && mkdir -p /work && chown devteam:devteam /work
COPY --from=build /src/target/release/dev-team /usr/local/bin/dev-team
USER devteam
ENV DEV_TEAM_HOME=/home/devteam/.dev-team
VOLUME ["/home/devteam/.dev-team"]
WORKDIR /work
ENTRYPOINT ["/usr/bin/tini", "--", "dev-team"]
# Default: the cron/heartbeat scheduler loop.
CMD ["gateway"]
