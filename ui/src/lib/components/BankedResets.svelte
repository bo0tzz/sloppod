<script lang="ts">
  import type { BankedResets } from '#lib/api.ts';
  import { absoluteTime } from '#lib/format.ts';

  /** The resets of its limits an account holds: "2 resets · first expires 17 Jan". */
  let { banked }: { banked: BankedResets } = $props();

  const first = $derived(
    banked.resets
      .map((reset) => reset.expires_at)
      .filter((at): at is string => at !== null)
      .sort((a, b) => Date.parse(a) - Date.parse(b))[0],
  );
  const date = (iso: string) => new Date(iso).toLocaleDateString(undefined, { day: 'numeric', month: 'short' });
  const count = $derived(`${banked.count} ${banked.count === 1 ? 'reset' : 'resets'}`);
  const labels = $derived([...new Set(banked.resets.map((reset) => reset.label).filter((label) => label))].join(', '));
  const title = $derived([labels, first && `First expires ${absoluteTime(first)}`].filter(Boolean).join('\n'));
</script>

<div class="text-muted" data-testid="banked-resets" title={title || undefined}>
  {first ? `${count} · first expires ${date(first)}` : count}
</div>
