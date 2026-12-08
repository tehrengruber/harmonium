paper: figures
	typst compile --root . paper/main.typ build/paper.pdf

figures:
	python3 experiments/plot_ablation.py

experiments:
	python3 experiments/run_agents.py --repos 48 --agents 1,2,4,8,16
	python3 experiments/analyze.py
