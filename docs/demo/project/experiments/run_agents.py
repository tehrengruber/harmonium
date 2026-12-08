"""Run the Harmonium on each repository with N agents per developer and log
merged pull requests per day."""

import argparse


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--repos", type=int, default=48)
    parser.add_argument("--agents", default="1,2,4,8,16")
    parser.add_argument("--weeks", type=int, default=6)
    args = parser.parse_args()
    for n in map(int, args.agents.split(",")):
        print(f"{args.repos} repositories x {n} agents for {args.weeks} weeks")


if __name__ == "__main__":
    main()
