import { useEffect, useId, useState } from "react";
import { hubErrorMessage } from "../lib/hub";
import { invokeHost } from "../lib/platform";
import { TerminalIcon } from "./Icons";
import "./NativeMachines.css";

interface WslMachinesProps {
  error?: string;
  on_open: (distribution: string) => void;
}

export function WslMachines({ error, on_open }: WslMachinesProps) {
  const id = useId();
  const [generation, setGeneration] = useState(0);
  const [distributions, setDistributions] = useState<string[]>();
  const [list_error, setListError] = useState<string>();
  const loading = !distributions && !list_error;
  useEffect(() => {
    let current = true;
    setDistributions(undefined);
    setListError(undefined);
    void invokeHost<string[]>("wsl_distributions").then((names) => {
      if (current) setDistributions(names);
    }).catch((reason: unknown) => {
      if (current) setListError(hubErrorMessage(reason));
    });
    return () => { current = false; };
  }, [generation]);

  return <section className="native-machines" aria-labelledby={id}>
    <header>
      <div><TerminalIcon /><h2 id={id}>WSL distributions</h2></div>
      <button type="button" disabled={loading} aria-label="Refresh WSL distributions"
        onClick={() => setGeneration((value) => value + 1)}>Refresh</button>
    </header>
    {error && <p className="hub-error" role="alert">{error}</p>}
    {list_error && <p className="hub-error" role="alert">{list_error}</p>}
    {loading && <p role="status">Looking for installed distributions…</p>}
    {distributions?.length === 0 && <p>No distributions found. Install a WSL distribution and refresh this list.</p>}
    {!!distributions?.length && <>
      <p>Open a distribution to start or reuse its Tokn daemon.</p>
      <ul className="native-machines__list">
        {distributions.map((name) => <li key={name}>
          <span dir="auto">{name}</span>
          <button type="button" aria-label={`Open WSL machine ${name}`} onClick={() => on_open(name)}>Open</button>
        </li>)}
      </ul>
    </>}
  </section>;
}
