<script lang="ts">
  // An age per docs/web-ui-redesign.md rule L5: the relative age as text,
  // the instant as the element's datetime and its hover title.
  let { at, age }: { at: string; age: string } = $props();
</script>

<time datetime={at} title={at}>{age}</time>
