// A slash command that needs its own npm dependency, declared as the package's Pi
// entrypoint: packages/coding-agent/src/core/extensions/loader.ts:809-839.
import ms from 'ms';
export default pi => {
  pi.registerCommand('conform-duration', { description: 'Convert a duration to milliseconds',
    handler: async (args, ctx) => ctx.ui.notify(`CONFORMANCE_DURATION ${args} = ${ms(args)} ms`, 'info') });
};
