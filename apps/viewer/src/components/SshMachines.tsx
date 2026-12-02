import { useId, useRef, useState } from "react";
import { validSshAlias } from "../lib/sshNativeClient";
import { TerminalIcon } from "./Icons";
import "./SshMachines.css";

interface SshMachinesProps {
  aliases: string[];
  error?: string;
  retry_alias?: string;
  on_open: (alias: string) => void;
  on_forget: (alias: string) => void;
}

export function SshMachines({ aliases, error, retry_alias, on_open, on_forget }: SshMachinesProps) {
  const id = useId();
  const add = useRef<HTMLButtonElement>(null);
  const [adding, setAdding] = useState(() => !!retry_alias && !aliases.includes(retry_alias));
  const [alias, setAlias] = useState(retry_alias ?? "");
  const destination = alias.trim();
  const valid = validSshAlias(destination);

  return <section className="ssh-machines" aria-labelledby={`${id}-title`}>
    <header>
      <div><TerminalIcon /><h2 id={`${id}-title`}>SSH machines</h2></div>
      <button ref={add} type="button" aria-expanded={adding} aria-controls={adding ? `${id}-form` : undefined}
        onClick={() => { setAdding((open) => !open); }}>
        Add SSH machine
      </button>
    </header>
    {error && <p className="hub-error" role="alert">{error}</p>}
    {adding && <form id={`${id}-form`} className="ssh-machines__form" onSubmit={(event) => {
      event.preventDefault();
      if (valid) on_open(destination);
    }}>
      <label htmlFor={`${id}-alias`}>SSH alias</label>
      <div>
        <input autoFocus id={`${id}-alias`} type="text" maxLength={255} required value={alias}
          autoComplete="off" autoCapitalize="none" spellCheck={false} placeholder="build-server"
          aria-invalid={Boolean(destination) && !valid} aria-describedby={`${id}-hint`}
          onChange={(event) => setAlias(event.target.value)} />
        <button type="submit" className="hub-connect-primary" disabled={!valid}>Connect</button>
        <button type="button" onClick={() => { setAdding(false); add.current?.focus(); }}>Cancel</button>
      </div>
      <p id={`${id}-hint`}>{destination && !valid ? "Enter an SSH alias or user@host."
        : "Use an SSH alias or user@host with Tokn installed on the remote machine."}</p>
    </form>}
    {aliases.length > 0 && <ul className="ssh-machines__list">
      {aliases.map((saved) => <li key={saved}>
        <span>{saved}</span>
        <div>
          <button type="button" aria-label={`Open SSH machine ${saved}`} onClick={() => on_open(saved)}>Open</button>
          <button type="button" aria-label={`Forget SSH machine ${saved}`} onClick={() => on_forget(saved)}>Forget</button>
        </div>
      </li>)}
    </ul>}
  </section>;
}
