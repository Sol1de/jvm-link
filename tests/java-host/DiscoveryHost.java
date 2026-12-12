public final class DiscoveryHost {
    private static native boolean check();
    private static native int admission();

    public static void fail() {
        throw new IllegalStateException("host operation failed");
    }

    public static final class RetransformTarget {
        public static int value() {
            return 1;
        }
    }

    private static String normalizeJavaVersion(String value) {
        return "1.8".equals(value) ? "8" : value;
    }

    private static int expectedAdmission(String value) {
        if ("1.8".equals(value) || "8".equals(value) || "17".equals(value) || "21".equals(value)) {
            return 1;
        }
        if ("7".equals(value)) {
            return -7;
        }
        if ("11".equals(value)) {
            return -11;
        }
        if ("22".equals(value)) {
            return -22;
        }
        return 0;
    }

    public static void main(String[] args) {
        if (args.length < 2) {
            throw new AssertionError("Expected adapter path and target Java version arguments");
        }
        String expectedJava = args[1];
        String original = System.getProperty("java.specification.version");
        if (!expectedJava.equals(normalizeJavaVersion(original))) {
            throw new AssertionError(
                "This technical host expected Java " + expectedJava + " but ran on " + original
            );
        }
        System.load(args[0]);
        try {
            String[] values = new String[] {"1.8", "8", "17", "21", "7", "11", "22", "", "unknown"};
            for (String value : values) {
                System.setProperty("java.specification.version", value);
                int expected = expectedAdmission(value);
                if (admission() != expected) {
                    throw new AssertionError("Wrong admission for " + value);
                }
            }
            System.clearProperty("java.specification.version");
            if (admission() != 0) {
                throw new AssertionError("Missing Java version was admitted");
            }
        } finally {
            System.setProperty("java.specification.version", original);
        }
        if (!check()) {
            throw new AssertionError("Discovery did not return the host JVM");
        }
        // The Java thread and VM must still work after repeated discovery.
        System.out.println(
            "Java " + expectedJava + " discovery and attachment scopes passed; host remains alive"
        );
    }
}
