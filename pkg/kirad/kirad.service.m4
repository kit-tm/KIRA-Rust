[Unit]
Description=KIRA Routing Daemon
Documentation=https://gitlab.kit.edu/kit/tm/telematics/kira/kira-rust
After=network.target
Before=network-online.target

[Service]
Environment="RUST_LOG=info"
ExecStart=BIN_DIR/kirad
ExecStopPost=ip link delete kira
Restart=on-failure

ProtectSystem=full
ProtectHome=yes
RuntimeDirectory=kirad
PrivateTmp=yes
PrivateDevices=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
CapabilityBoundingSet=CAP_NET_ADMIN CAP_NET_BIND_SERVICE
NoNewPrivileges=yes


[Install]
WantedBy=multi-user.target
