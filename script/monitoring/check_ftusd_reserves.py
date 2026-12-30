#!/usr/bin/env python3
"""Warn before the ftUSD price oracle can lose its reserve-backed price.

FtUSDPriceOracle values ftUSD from its reserves only while every reserve coin has a
Chainlink feed younger than MAX_FEED_AGE (30 h). This read-only check reports, in time to
act, a reserve coin that is new, has a feed Chainlink does not own, or has a price close to
that limit. Prints nothing and exits 0 when all is well; exits 1 with one line per problem.

    python3 script/monitoring/check_ftusd_reserves.py [--rpc-url URL]
"""

import argparse
import subprocess
import sys
import time

ORACLE = "0x7b714d47248776244cf25c794985d0444bd7a3c6"
DEFAULT_RPC = "https://ethereum-rpc.publicnode.com"
WARN_SHARE_OF_MAX_AGE = 0.9
# Reserve coins reviewed on 30 Dec 2026. Add a coin only after checking its feed.
REVIEWED = {
    "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48": "USDC",
    "0xdac17f958d2ee523a2206206994597c13d831ec7": "USDT",
    "0x4c9edd5852cd905f086c759e8383e09bff1e68b3": "USDe",
    "0xf939e0a03fb07f59a73314e73794be0e57ac1b4e": "crvUSD",
    "0xe343167631d89b6ffc58b88d6b7fb0228795491d": "USDG",
}


def caller(rpc_url):
    def call(to, signature, *args):
        for attempt in range(4):
            done = subprocess.run(
                ["cast", "call", to, signature, *map(str, args), "--rpc-url", rpc_url],
                capture_output=True, text=True, timeout=30,
            )
            if done.returncode == 0:
                return [line.split(" [")[0].strip() for line in done.stdout.strip().splitlines()]
            time.sleep(attempt + 1)
        raise RuntimeError(f"{signature} on {to} failed: {done.stderr.strip()[-160:]}")

    return call


def problems(call, now):
    found = []
    chainlink = call(ORACLE, "CHAINLINK_FEED_OWNER()(address)")[0].lower()
    max_age = int(call(ORACLE, "MAX_FEED_AGE()(uint256)")[0])
    mint = call(ORACLE, "MINT_AND_REDEEM()(address)")[0]
    router = call(mint, "oracle()(address)")[0]
    for index in range(int(call(mint, "collateralCount()(uint256)")[0])):
        token = call(mint, "collateralAt(uint256)(address)", index)[0].lower()
        name = REVIEWED.get(token)
        if name is None:
            name = call(token, "symbol()(string)")[0].strip('"')
            found.append(f"new ftUSD reserve coin {name} ({token}): review its price feed")
        feed = call(
            router, "priceFeed(address)(address,uint256,uint32,uint16,bool,bool)", token
        )[0]
        if int(feed, 16) == 0:
            found.append(f"{name}: no price feed")
            continue
        if call(feed, "owner()(address)")[0].lower() != chainlink:
            found.append(f"{name}: feed {feed} is not owned by Chainlink")
        age = now - int(call(feed, "latestRoundData()(uint80,int256,uint256,uint256,uint80)")[3])
        if age > max_age * WARN_SHARE_OF_MAX_AGE:
            found.append(f"{name}: price is {age / 3600:.1f} h old, limit {max_age / 3600:.0f} h")
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--rpc-url", default=DEFAULT_RPC)
    found = problems(caller(parser.parse_args().rpc_url), time.time())
    print("\n".join(found), end="\n" if found else "")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
