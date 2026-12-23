const { greet } = require('@playground/utils');

exports.banner = (name) => `*** ${greet(name)} ***`;
