graph [
  node [
    id 0
    label "k0"
    config [
      node_id "979331f1d40a9b90bf7c37b3891b"
      name "k0"
      image "kirad"
    ]
  ]
  node [
    id 1
    label "k1"
    config [
      node_id "ae12973120613ef76e954a66c971"
      name "k1"
      image "kirad"
    ]
  ]
  node [
    id 2
    label "k2"
    config [
      node_id "c1f9a5514a50188efb625c14d476"
      name "k2"
      image "kirad"
    ]
  ]
  node [
    id 3
    label "k3"
    config [
      node_id "329c1e15cdc2ad45dac49f9e7384"
      name "k3"
      image "kirad"
    ]
  ]
  node [
    id 4
    label "s0"
    switch 1
    snooping 1
    querier 1
    query_interval 2
    query_response_interval 1
    membership_interval 6
    querier_interval 5
    startup_query_interval 1
  ]
  edge [
    source 0
    target 4
  ]
  edge [
    source 1
    target 4
  ]
  edge [
    source 2
    target 4
  ]
  edge [
    source 3
    target 4
  ]
]
