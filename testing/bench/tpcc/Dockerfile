# SPDX-License-Identifier: AGPL-3.0-only
# go-tpc at a pinned commit (ADR 0018); the arguments come from ../pins.env.
ARG GOLANG_IMAGE
ARG DEBIAN_IMAGE
FROM ${GOLANG_IMAGE} AS build
ARG GO_TPC_COMMIT
# GOEXPERIMENT=jsonv2 as in go-tpc's own Makefile.
RUN git clone https://github.com/pingcap/go-tpc.git /src \
 && cd /src && git checkout "$GO_TPC_COMMIT" \
 && GOEXPERIMENT=jsonv2 CGO_ENABLED=0 go build -trimpath -o /go-tpc ./cmd/go-tpc

FROM ${DEBIAN_IMAGE}
COPY --from=build /go-tpc /usr/local/bin/go-tpc
ENTRYPOINT ["go-tpc"]
