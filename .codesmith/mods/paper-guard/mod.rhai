// paper-guard: deny-only policy floor for the paper-trading phase.
// Blocks destructive shell commands and live broker/exchange hosts.
// Paper/sandbox hosts pass: paper-api.alpaca.markets, sandbox.tradier.com,
// Coinbase sandbox, Binance testnet/demo.
fn live_reason(s) {
    if s.contains("rm -rf") {
        return "rm -rf needs human confirmation";
    }
    if s.contains("api.alpaca.markets") && !s.contains("paper-api.alpaca.markets") {
        return "live Alpaca host blocked: paper phase only, use paper-api.alpaca.markets";
    }
    if s.contains("api.tradier.com") {
        return "live Tradier host blocked: paper phase only, use sandbox.tradier.com";
    }
    if s.contains("api.binance.com") || s.contains("fapi.binance.com") || s.contains("api.exchange.coinbase.com") {
        return "live exchange host blocked: paper phase only";
    }
    ""
}

register_guard(|e| {
    let target = if e.name == "exec_shell" {
        e.input.command
    } else if e.name == "fetch_url" {
        e.input.url
    } else {
        ""
    };
    let r = live_reason(target);
    if r != "" {
        return r;
    }
    ()
});
