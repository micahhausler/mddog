flowchart LR
  A[Start here] -->|yes| B{Choice}
  subgraph G [Group]
    B --> C(Round)
  end
===
sequenceDiagram
  participant A
  participant B
  A->>B: Hello
  Note over A,B: a note
  activate B
  B-->>A: Back
  deactivate B
===
stateDiagram-v2
  [*] --> Idle
  Idle --> Busy: work
===
classDiagram
  Animal <|-- Duck
  Animal : +int age
===
erDiagram
  CUSTOMER ||--o{ ORDER : "places order"
  CUSTOMER {
    string name "customer name"
  }
===
pie title Pets
  "Dogs" : 60
  "Cats" : 39
  "Fish" : 1
===
gantt
  dateFormat YYYY-MM-DD
  section A
  Task :a1, 2026-01-01, 7d
===
%% a comment first
flowchart TD
  A --> B
  style A fill:#E2E8F0,stroke:#E2E8F0
