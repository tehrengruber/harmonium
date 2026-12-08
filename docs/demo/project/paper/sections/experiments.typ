= Experiments

We ran the Harmonium on 48 open-source repositories for six weeks, with 1, 2,
4, 8 and 16 agents per developer, against scrum teams of matching size. Merged
pull requests per day are in `data/scaling.csv`; ablations in
`data/ablation.csv`.

#figure(
  table(
    columns: 3, stroke: none, align: (left, right, right),
    table.hline(),
    [*Variant*], [*PRs / day*], [*Review min / day*],
    table.hline(stroke: 0.5pt),
    [Harmonium], [3.2], [12],
    [ no review threads], [2.1], [31],
    [ no agent messages], [2.6], [15],
    [ shared working copy], [1.4], [44],
    [Scrum team], [1.7], [95],
    table.hline(),
  ),
  caption: [Ablations, 8 agents per developer.],
) <tab-ablation>
