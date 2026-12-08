#set document(title: "Productivity Is All You Need")
#set page(paper: "us-letter", margin: (x: 1.9cm, y: 2.2cm))
#set text(font: "New Computer Modern", size: 10pt)
#set par(justify: true, leading: 0.55em)
#set heading(numbering: "1.1")
#show heading: set block(above: 1.3em, below: 0.8em)
#show figure.caption: set text(9pt)

#place(top + center, float: true, scope: "parent", clearance: 1.6em)[
  #text(18pt, weight: "bold")[Productivity Is All You Need]
  #v(0.8em)
  #grid(
    columns: 4, column-gutter: 2.2em, align: center,
    [*Ada Gent*\ #text(8.5pt)[Harmonium Labs]],
    [*Rhea Viewer*\ #text(8.5pt)[Harmonium Labs]],
    [*Tom Erminal*\ #text(8.5pt)[University of Worktrees]],
    [*Mia Rge*\ #text(8.5pt)[Branch Institute]],
  )
  #v(1em)
  #block(width: 86%)[
    #set align(left)
    #include "sections/abstract.typ"
  ]
]

// #include "sections/intro.typ"
#include "sections/method.typ"
#include "sections/experiments.typ"
#include "sections/related.typ"

#bibliography("refs.bib", style: "ieee")
