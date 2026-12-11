[Unit]
Description=KIRA DHT Module
Documentation=https://gitlab.kit.edu/kit/tm/telematics/kira/kira-rust
Requires=kira-dht.socket
After=kira-dht.socket
# Not required: kira-dht waits for kirad (kirad.service or kirad@.service) and
# reconnects whenever it restarts. Ordered after kirad if both start together.
After=kirad.service

[Service]
Environment="RUST_LOG=info"
# Keeps the ownership of entries across restarts
StateDirectory=kira-dht
StateDirectoryMode=0700
ExecStart=BIN_DIR/kira-dht --secret-file ${STATE_DIRECTORY}/secret
Restart=on-failure

ProtectSystem=full
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
CapabilityBoundingSet=
NoNewPrivileges=yes

[Install]
Also=kira-dht.socket
WantedBy=multi-user.target
