[Unit]
Description=KIRA DNS Resolver
Documentation=https://gitlab.kit.edu/kit/tm/telematics/kira/kira-rust/-/blob/main/docs/dns.md
Wants=kira-dht.socket kirad.service
After=kira-dht.socket kira-dht.service kirad.service

[Service]
Environment="RUST_LOG=info"
ExecStart=BIN_DIR/kira-dns
Restart=on-failure

ProtectSystem=full
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
RestrictAddressFamilies=AF_UNIX AF_INET6
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=yes

[Install]
WantedBy=multi-user.target
