graph [
  node [
    id 0
    label "k0"
    config [
      node_id "3c4a555cf367f7961351531e323b"
      name "k0"
      image "kirad"
    ]
  ]
  node [
    id 1
    label "k1"
    config [
      node_id "a7aa787c0ca75b3942fdf2c658bc"
      name "k1"
      image "kirad"
    ]
  ]
  node [
    id 2
    label "k2"
    config [
      node_id "c6b91be0615402fc77bebf783218"
      name "k2"
      image "kirad"
    ]
  ]
  node [
    id 3
    label "k3"
    config [
      node_id "b51342b2e9d36405deb829da33fe"
      name "k3"
      image "kirad"
    ]
  ]
  node [
    id 4
    label "k4"
    config [
      node_id "585520d59a656201fca19c6cb1fa"
      name "k4"
      image "kirad"
    ]
  ]
  node [
    id 5
    label "s0"
    switch 1
  ]
  node [
    id 6
    label "s1"
    switch 1
  ]
  edge [
    source 0
    target 5
  ]
  edge [
    source 1
    target 5
  ]
  edge [
    source 2
    target 6
  ]
  edge [
    source 3
    target 6
  ]
  edge [
    source 3
    target 4
  ]
  edge [
    source 5
    target 6
  ]
]
