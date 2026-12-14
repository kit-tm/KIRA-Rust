[Unit]
Description=r2kad — A KIRA routing daemon written in Rust
After=network.target
Before=network-online.target

[Service]
Environment=RUST_LOG="info"
Environment="KIRAD_VARLINK=unix:/run/kirad/%i/edu.kit.tm.telematics.kira"
ExecStart=BIN_DIR/kirad -e "%I"
ExecReload=kill -HUP $MAINPID
Restart=on-failure

ProtectSystem=full
ProtectHome=yes
RuntimeDirectory=kirad/%i
PrivateTmp=yes
PrivateDevices=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
CapabilityBoundingSet=CAP_NET_ADMIN CAP_NET_BIND_SERVICE
NoNewPrivileges=yes

[Install]
WantedBy=multi-user.target
