set working-directory := '..'

# List dev targets.
[default]
[private]
help:
    @{{ just_executable() }} --list dev

# Start the server and the Grafana stack in the background, waiting until both are ready.
start:
    pitchfork start server

# Start only the Grafana + Tempo + Prometheus stack in the background.
otel:
    pitchfork start otel

# Run the server in the foreground.
[positional-arguments]
run *args:
    cargo run -p claveso-server -- "$@"

# Stop every background service of this project.
stop:
    pitchfork stop --local

# Follow the logs of a background service.
logs name="server":
    pitchfork logs "{{ name }}" --tail
