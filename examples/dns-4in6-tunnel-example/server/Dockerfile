FROM kira-example-base

RUN apt update && \
    apt install -y python3-fastapi python3-hypercorn \
    && rm -rf /var/lib/apt/lists/*
# COPY conf file and executable
COPY server.conf /etc/supervisor/conf.d
COPY server.py server.py
