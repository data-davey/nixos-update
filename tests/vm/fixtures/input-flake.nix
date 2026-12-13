{
  description = "test input";

  outputs = { self }: {
    marker = builtins.readFile ./marker;
  };
}
