FROM docker.io/library/rust:1-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && touch src/main.rs && cargo fetch --locked
COPY src/ src/
COPY web/ web/
RUN cargo build --release --locked

FROM docker.io/library/eclipse-temurin:25-jdk AS agent
WORKDIR /src
COPY GatewayAgent.java ./
RUN javac --release 17 GatewayAgent.java \
    && echo 'Premain-Class: GatewayAgent' | jar cfm agent.jar /dev/stdin *.class

FROM scratch AS ibc-release
ADD https://api.github.com/repos/IbcAlpha/IBC/releases/latest /ibc.json

FROM docker.io/library/debian:trixie-slim AS tools
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl jq unzip
WORKDIR /tmp
RUN apt-get download novnc && dpkg-deb -x novnc_*.deb novnc \
    && mkdir /opt/novnc && cd novnc/usr/share \
    && cp -r novnc/core novnc/vendor doc/novnc/copyright /opt/novnc/
COPY --from=ibc-release /ibc.json ibc.json
RUN set -eu; \
    jq -e '.assets[] | select(.name | test("^IBCLinux-.+[.]zip$"))' ibc.json > asset.json; \
    url=$(jq -er '.browser_download_url | select(startswith("https://github.com/IbcAlpha/IBC/releases/download/"))' asset.json); \
    digest=$(jq -er '.digest | select(test("^sha256:[a-f0-9]{64}$"))' asset.json); \
    curl --proto '=https' -fsSL --retry 3 -o ibc.zip "$url"; \
    echo "${digest#sha256:}  ibc.zip" | sha256sum -c -; \
    unzip -q ibc.zip IBC.jar LICENSE.txt version scripts/ibcstart.sh -d /opt/ibc; \
    echo "IBC $(cat /opt/ibc/version)"

FROM tools AS gateway-amd64
ADD https://download2.interactivebrokers.com/installers/ibgateway/latest-standalone/ibgateway-latest-standalone-linux-x64.sh gateway.sh

FROM tools AS gateway-arm64
ADD https://download2.interactivebrokers.com/installers/ibgateway/latest-standalone/ibgateway-latest-standalone-linux-arm.sh gateway.sh

FROM gateway-${TARGETARCH} AS gateway
ARG GATEWAY_SHA256
RUN set -eu; \
    if [ -n "$GATEWAY_SHA256" ]; then echo "$GATEWAY_SHA256  gateway.sh" | sha256sum -c -; fi; \
    dest=/opt/Jts/ibgateway/standalone; \
    sh gateway.sh -q -dir "$dest"; \
    test -x "$dest/jre/bin/java"; \
    unzip -p "$dest"/jars/twslaunch-[0-9]*.jar twslaunch/ji18n/LauncherLanguage.properties \
        | sed 's/ *= */=/' > labels; \
    for label in 'ib_token_protocol_name_4=Mobile Authenticator app' \
        'Enter_mobile_authenticator_app_code=Enter Mobile Authenticator app code' \
        'Continue_Login=Continue Login' \
        'Reconnect_This_Session=Reconnect This Session' \
        'Disconnect_Other_Session=Disconnect Other Session'; do \
        grep -Fx "$label" labels; \
    done; \
    mv "$dest/ibgateway" "$dest/ibgateway1"; \
    chmod -R a+rX /opt/Jts /opt/ibc

FROM docker.io/library/debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates tini tzdata xvfb xauth x11vnc fonts-dejavu-core \
    libxtst6 libgtk-3-0t64 libasound2t64 libnss3 libgbm1 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=gateway /opt/ /opt/
COPY --from=agent /src/agent.jar /opt/agent.jar
COPY gateway.sh /opt/gateway.sh
COPY --from=build /src/target/release/ibkr /usr/local/bin/ibkr
WORKDIR /data
USER 1000:1000
ENTRYPOINT ["/usr/bin/tini", "-g", "--", "/usr/local/bin/ibkr"]
